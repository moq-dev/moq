# [S] Limit what one ingested publisher's live tracks hold

## Goal

An RTMP, SRT, or WHIP publisher, or an RTSP source `moq-cli` imports, holds at most 256 MB, plus the frame being written, across the newest groups of all its tracks by default, as a native MoQ session does, however many tracks it opens. An embedder can change or lift that limit. A publisher past it loses its own cached frames, never another publisher's, and keeps publishing.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12819](https://github.com/moq-dev/moq/issues/12819)):
- ✅ A 256 MB total per ingested publisher by default, adjustable, dropping cached frames past it (rejected: a setting with no default, which leaves anyone who doesn't set it exposed; closing).
- ✅ The moq-net setting goes on the origin handle, so everything published through one handle shares one limit (rejected: a `RouteOptions` field, which can't cover several broadcasts at once; a shareable budget type, a larger API nobody has asked for).
- ✅ Every user of `Ingest` gets the default, including the WHEP pull and moq-cli's HLS import.
- ✅ `Ingest::live_edges: None` keeps the limit already on the caller's handle (rejected: removing every limit).

Why one track's bound is not enough: each group copy sheds its front past `MAX_CACHE_BYTES` (32 MiB, `rs/moq-net/src/model/group.rs`), but the cache never evicts a live track's newest group, and nothing bounds the tracks. The FLV importer keys video and audio each by a one-byte track id (`rs/moq-mux/src/container/flv/import.rs`), so one RTMP connection can open up to 512 tracks and hold about 16 GiB.

Guidance:

1. **moq-net**: make `origin::Producer::with_own_budgets` (`rs/moq-net/src/model/origin.rs`) public as `with_live_edges(Option<u64>)`, still used by the lite and ietf sessions. Document that it also gives the handle its own allocation budget for frames in flight. Reuse `cache::Edges` and its shedding order unchanged: floor protection first, then frames readers took, then the lowest-priority and longest-quiet tracks.
2. **moq-mux**: add `Ingest::live_edges: Option<u64>` (`rs/moq-mux/src/ingest.rs`), defaulting to `session::Limits::default().live_edges` rather than a second copy of the number. `None` leaves whatever budget the caller's `origin::Producer` handle already has, so an embedder can still share one budget across publishers.
3. **Every user of `Ingest` applies it**, creating a fresh budget each time it accepts or dials a publisher, so clones of one `Ingest` share the limit's value and never its bytes. That covers the moq-rtmp server and dial, the moq-srt server and dial, WHIP, the WHEP pull, and moq-cli's RTSP and HLS imports. [#10686](https://github.com/moq-dev/moq/pull/10686) removed `Ingest::rate` because some gateways ignored it, so don't repeat that. moq-rtsp itself takes no `Ingest`: `Client::pull` writes into a broadcast its caller already created, and the budget is fixed when that broadcast's route opens. Its docs should tell an embedder to call `with_live_edges` on the origin handle first.
4. **An evicted copy never ends the publisher**: reclaiming a whole edge aborts a copy that is still receiving a frame. The fMP4 and generic container paths use `create_frame`, so check that an import whose group was aborted this way continues at its next group instead of failing the connection.
5. **Floors**: a pool with a floor (`cache::Config::with_floor`) now bills an ingested track's floor to this budget too, as it does for a native client session. Say so on the new field.
6. **Tests**: first show the problem, with an FLV publisher opening many tracks that never start a second group holding more than the limit. Then assert that the total stays within the limit plus the one frame being written, that the publisher stays connected, that a second publisher on the same pool loses nothing, that a normal one-video, one-audio publisher sheds nothing, and that `None` keeps today's behavior. Cover each gateway's wiring, so one that ignores the field fails.

Public API: additive (`origin::Producer::with_live_edges` on moq-net, `Ingest::live_edges` on moq-mux). JS has no cache budget, so nothing changes there. Wire: none.

## Closes

- [#12819](https://github.com/moq-dev/moq/issues/12819)

## Related

- [Cache fairness](/quest/0.24/cache-fairness.md) - shares the pool between publishers, where this bounds what it can't evict
