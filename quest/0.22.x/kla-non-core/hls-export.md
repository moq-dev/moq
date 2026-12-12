# [M] Prove moq-hls export grid, segment window, and driver invariants with kla

## Goal

Exhaustively check `moq-hls` export's segment grid placement, rendition playlist window and recorder cursor state, and lead-priority task driver (`rs/moq-hls/src/export/{grid,segments,renditions,driver}.rs`) with `kla` and `kla::live` in `cargo nextest`, proving multi-edge segment agreement, monotonic discontinuities and cursor delivery across reconfigures and cuts, and clean driver drain without stranded tasks.

Non-goals: DASH MPD export (`rs/moq-hls/src/export/mpd.rs`, scheduled for deletion in [delete-hls-dash](/quest/0.23/delete-hls-dash.md)), LL-HLS byte-range part cutting ([ll-hls/parts](/quest/0.22.x/ll-hls/parts.md) extends these invariants when parts land), CMAF box byte layout (tested by muxer/conformance suites), or standalone `.tla` specs.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan`):
- ✅ Run `moq-hls` export `kla` proofs now on `kla 0.4.0` (`Machine` + `kla::live`), ahead of [ll-hls/parts](/quest/0.22.x/ll-hls/parts.md), so LL-HLS part cutting builds on proved grid and window invariants (rejected: gating `moq-hls` proofs behind `ll-hls/parts` or `kla::history`).

Scope:

1. **Grid placement and multi-edge agreement (`export/grid.rs`)**:
   - Check pure `Machine` transitions for two exporters observing the same bounded stream of groups, frames, pauses, overruns, and `GROUP_END` arrivals from different join points and arrival orders.
   - Prove `EdgeAgreement` (identical segment numbers, `EXT-X-MEDIA-SEQUENCE`, and gap slots for every segment both edges prove whole), `GroupNeverSplit`, and `ExtinfBounded` (`EXTINF <= 2 * segment_length`).
2. **Segment window, recorder cursor, and discontinuities (`export/segments.rs`, `export/renditions.rs`)**:
   - Extract or drive pure transitions across `Phase::{Live, Ended, Cut, Failed}`, `MAX_SEGMENTS` eviction, resets, reconfigures, and publisher-run restarts.
   - Prove `CutIsFrozen` (no later append, trim, or failure mutates a cut window), `DiscontinuityMonotonic` per `(Kind, name)` across reconfigures and restarts, and `CursorNoDuplicateOrSilentGap` (a `segments::Consumer` either yields each consecutive segment once or observes eviction/reset explicitly).
3. **Driver lead priority and drain (`export/driver.rs`)**:
   - Model `Driver` (`leads` vs `tasks` lanes, inbox close, `Broadcaster::drop` while a recording cursor holds a rendition alive) with `kla::live`.
   - Prove a catalog reconfigure on `leads` always retires its rendition before the rendition's media watcher on `tasks` consumes post-reconfigure groups, and `Driver` always reaches `Poll::Ready(())` once all owners drop.
4. Add witness (`find`) or negative-control checks proving each invariant fails on a broken variant. Fix small non-breaking root causes inline; file reproducible fix quests for larger ones.

Public API: none. Wire: none.

## Related

- [Cut HLS segments into byte-range parts](/quest/0.22.x/ll-hls/parts.md) - extends `grid::RULES` and open-segment placement atop these proved invariants
- [Delete MPEG-DASH MPD export from moq-hls](/quest/0.23/delete-hls-dash.md) - removes DASH MPD so these proofs target HLS only
