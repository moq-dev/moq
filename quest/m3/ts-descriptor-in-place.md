# [S] Allow in-place metadata ES descriptor updates in moq-mpegts

## Goal

`drafts/draft-lcurley-moq-mpegts.md`, `ts::Import`, and `ts::Export` allow non-decoder ES descriptor changes (such as ISO 639 language, parental/content rating, or subtitle/teletext metadata) to update `mpegts.tracks[name].descriptors` in place while incrementing the exported PMT version without closing or rotating the live MoQ track, keeping track rotation for `pid`, `stream_type`, carriage (`verbatim` / `pesPacket` / decoded), or codec/decoder-affecting changes.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ update `drafts/draft-lcurley-moq-mpegts.md` (`## tracks`) so metadata-only ES descriptor edits update `mpegts.tracks[name].descriptors` in place rather than tearing down and rotating live MoQ tracks (rejected: rotating the MoQ track on every descriptor edit).

Split into its own wire-phase `m3` quest (sorts into the wire phase after the `0.22.0` cut per [m3](/quest/m3/README.md)) so it neither blocks the `0.22.0` cut nor holds up the patch-shippable import bug fixes in [ts-import-bugs](https://github.com/moq-dev/moq/blob/f2308468975ef9cd6cbfe293e4b6d0ecbd16fcf1/quest/m3/ts-import-bugs/README.md): the draft relaxation is a wire change, and an exporter built before it keeps a listed track's `descriptors` fixed after creation (`ts::Export` in `rs/moq-mux/src/container/ts/export.rs`), so it shows stale descriptors until it rejoins: accepted as stale metadata, never a decode failure.

Implementation guidance:
- Update `drafts/draft-lcurley-moq-mpegts.md` (`## tracks`) to distinguish metadata-only ES descriptor updates (allowed in place on `mpegts.tracks[name].descriptors`) from `pid`, `stream_type`, carriage (`verbatim` / `pesPacket` / decoded), or codec/decoder-affecting changes (which still end the track and open a new track name).
- Update `ts::Import` (`rs/moq-mux/src/container/ts/import.rs`) to update `mpegts.tracks[name].descriptors` in place on metadata-only ES descriptor revisions instead of rotating the MoQ track.
- Update `ts::Export` (`rs/moq-mux/src/container/ts/export.rs`) to detect in-place `descriptors` updates on live tracks and emit an incremented PMT version without interrupting media delivery.
- Add round-trip tests covering in-place language/metadata descriptor edits (PMT version increments, track stays continuous) alongside `pid`, `stream_type`, carriage, and decoder edits (track still rotates).

Public API: none. Wire: relaxes `draft-lcurley-moq-mpegts` (`## tracks`) to permit in-place metadata ES descriptor updates on `mpegts.tracks` entries.
