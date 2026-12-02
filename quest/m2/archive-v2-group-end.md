# [S] Persist and replay declared GROUP_END in moq-archive v2

## Goal

Before `moq-archive` v2 first publishes at `0.22.0`, recordings persist and replay each group's declared `GROUP_END` (including when `GROUP_END` arrives after the group's last frame already flushed, without overwriting under `PutMode::Create`), and `rs/moq-archive` documents the per-object version bump rule (readers decode `2..=CURRENT`, expand-before-contract) for future fields instead of adding TLV or skippable file machinery.

Non-goals: recording `SUBSCRIBE_SKIP` holes (handled post-cut in `m3` via object v3) or HLS VOD metadata indexing ([hls-archive-vod](/quest/m3/hls-archive-vod.md)).

## Plan

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10219](https://github.com/moq-dev/moq/issues/10219)):
- ✅ Place in `m2` before `0.22.0` publishes `moq-archive` `VERSION = 2` (rejected: deferring `GROUP_END` to `m3` / object v3 after `0.22.0`): `VERSION = 2` is unpublished until `0.22.0` cuts, so persisting `GROUP_END` now avoids shipping recordings that lose pause boundaries and avoids an immediate v2->v3 transition right after `0.22.0`.
- ✅ Store optional declared `end` inline per entry in v2 objects when known at flush time AND allow a zero-frame/end-only record when `GROUP_END` arrives after the group's last frame was already flushed, never overwriting an already-flushed object under `PutMode::Create` (rejected: delaying flush of the last group until `GROUP_END` arrives, which stalls live archive visibility).
- ✅ Evolve future object fields (such as `SUBSCRIBE_SKIP` in `m3`) by bumping the per-object version while keeping readers backward-compatible across `2..=CURRENT` and rolling out expand-before-contract, with no TLV extensions and no unknown dot-file skipping (rejected: adding TLV extension records + dot-file skipping to v2; deferring `#10219` itself to v3 in `m3`).

Implementation guidance:
- Update `rs/moq-archive/src/layout.rs` (and crate docs in `rs/moq-archive/src/lib.rs`) to:
  - Carry optional declared `GROUP_END` (`Option<u64>`, in the track's timescale when timed) per `Entry` in v2 objects, keeping the positional single-prefix header layout clean for ranged header-only GETs.
  - Permit an end-only / zero-frame record when `GROUP_END` arrives post-flush without breaking `Start` ordering or `PutMode::Create` write-once semantics.
  - Document that future additive object fields take a new per-object version decoded alongside earlier versions (`2..=CURRENT`, rolled out expand-before-contract).
- Update `rs/moq-archive/src/producer/track.rs` to read `group.end()` before dropping `current`, flushing an end-only update if the group's last frame already flushed, and keep `end` unknown (`None`) when the source declared none.
- Update both live and historical replay in `rs/moq-archive/src/consumer/track.rs` to call `finish_at` when a declared end is stored and `finish` when absent.
- Add round-trip tests covering pauses, post-flush `GROUP_END`, and both live and historical replay.

Public API: none (stored `moq-archive` v2 format, unpublished until `0.22.0`). Wire: none.

## Closes

- [#10219](https://github.com/moq-dev/moq/issues/10219)

## Related

- [Index and serve archived broadcasts as HLS VOD over metadata-only subscriptions](/quest/m3/hls-archive-vod.md) - reads `GROUP_END` and adds `SUBSCRIBE_SKIP` via a per-object version bump post-cut
- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - archive hole verdicts follow via the same per-object version bump
