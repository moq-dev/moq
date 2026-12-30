# [S] Coalesce concurrent vod::Scan runs when serving recorded HLS segments

## Goal

Eliminate duplicate per-viewer `vod::Scan` work in `rs/moq-hls`'s `Rendition::recorded` (`rs/moq-hls/src/export/rendition/vod.rs:382`) so concurrent viewers requesting the same recorded segment share one in-flight scan (just as `listing.configs[entry.config].coalesce(...)` shares segment cutting), preserving stateless per-server answering without requiring prior playlist rendering.

Non-goals: rewriting `rs/moq-hls`'s live/VOD indexing architecture (evaluated separately in [hls-unified-index-spike.md](/quest/0.23.x/hls-unified-index-spike.md)), changing HLS playlist/segment formats, or breaking public `moq-hls` APIs (`just api-diff --deny` passes).

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan` 24h repository audit of [#14998](https://github.com/moq-dev/moq/issues/14998)): ✅ triage `#14998` as a `[S]` additive performance quest in `0.23.x`, linked to [hls-unified-index-spike.md](/quest/0.23.x/hls-unified-index-spike.md) (if that spike returns a keep verdict and replaces `vod.rs` first, fold/retire this quest into that cutover).

Baseline from `#14998` (measured on `recorded_ladders` fixture, 4 CPUs): `Rendition::recorded` starts each `Want::Slots(n, n)` scan `LEAD = 4` segments early (`rs/moq-hls/src/export/rendition/vod.rs:51,893`), scanning ~7 segments per request (~90 audio groups per 2 s segment), accounting for ~80% of request-handler CPU samples (~3–6 ms/audio segment for 1 client, ~15–37 ms across 13 concurrent clients in release builds).

Steps:

1. **Coalesce in-flight recorded scans (`rs/moq-hls/src/export/rendition/vod.rs`):**
   - Share/single-flight concurrent `Scan` work keyed by `(rendition, segment_id)` (or widen `coalesce` around scan + cut) while keeping the map bounded and dropping entries once no waiter remains (so memory stays bounded and stateless per-server serving is preserved).
   - Check whether `LEAD` or repeated catalog-history scans inside `vod::Scan` can be avoided cleanly when an already-settled span covers the target slot, without regressing continuity or GOP alignment.
2. **Verify and measure:**
   - Add deterministic concurrency tests verifying N concurrent requests for the same recorded audio/video segment execute only one underlying scan and return identical `segments::Parts` (including error/cancellation propagation when one caller drops early).
   - Measure before/after on `recorded_ladders` with 13 concurrent clients (release build) and record the measured reduction in PR `## Validation`.
   - Run `just test hls-player`, `just api-diff --deny`, `just check`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14998](https://github.com/moq-dev/moq/issues/14998)

## Related

- [Spike: unified moq-lite-08 stateless timeline index for moq-hls](/quest/0.23.x/hls-unified-index-spike.md) - if this spike lands a keep verdict and replaces `vod.rs` first, fold/retire this quest into that cutover
