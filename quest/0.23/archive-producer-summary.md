# [S] Return an opaque Summary of track end positions from moq_archive::Producer::run

## Goal

Change `moq_archive::Producer::run(self)` in `0.23` to return `Result<Summary>`, an opaque type exposing each recorded track's clean end position (`Option<Position>`) and a `Config` handoff helper for `Config::starts`, so a recorder handing off a live broadcast to a successor does not have to wrap `ObjectStore` and parse on-disk `end` markers.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11412](https://github.com/moq-dev/moq/issues/11412)): ✅ break `Producer::run()` in `0.23` to return an opaque `Summary` with per-track clean end lookup and a `Config` handoff helper, omitting join-point tracking for now (rejected: returning a `Vec` or raw `HashMap`; adding join-point probing via `poll_largest` now; adding a separate additive observer handle in `0.22.x`; closing and letting callers inspect storage).

Implementation:
1. **Opaque `producer::Summary` type:** Define `pub struct Summary` in `rs/moq-archive/src/producer/mod.rs` (re-exported if appropriate) with private storage so future fields (such as initial join points) stay additive:
   - `pub fn end(&self, track: &str) -> Option<Position>` — returns the track's exclusive clean end position written to `<track>/end`, or `None` if the track was not held or stopped without a clean end.
   - `pub fn tracks(&self) -> impl Iterator<Item = (&str, Option<Position>)>` — iterates over every held track's name and clean end position (avoiding a `Vec` return).
   - Handoff helper on `producer::Config` (e.g. `Config::with_starts(self, summary: &Summary) -> Self` or `Summary::next_starts`): populates `Config::starts` from each track's clean end position so a successor starts right after what this archive stored. Document and test the group-key rule for both group-boundary ends (`end.frame == 0` -> start at `end.group`) and mid-group `Finisher` seals (`end.frame > 0` -> document clearly whether the successor starts at `end.group` or `end.group + 1` given `Config::starts` is group-granular).
2. **Return `Result<Summary>` from `Producer::run(self)`:** Cover every completion path consistently:
   - Normal broadcast end: include each held track's clean `end` (including untouched resumed tracks that already held a stored `end`, and `None` for tracks that stopped without finishing).
   - `Finisher::finish`: include each sealed track's written `End::Finish` position (`track.end.unwrap_or(track.reached)`).
   - Already-complete prefix (`.end` already present on `resume::load`): load each stored track's `end` into `Summary` rather than returning an empty summary, so retrying a finished producer still reports its handoff positions.
   - Empty finished prefix (no tracks stored): return an empty `Summary`.
3. **Update callers and migration notes:** Update in-repo callers (`rs/moq-cli/src/archive.rs`, `rs/moq-hls/src/export/archive_tests.rs`, `rs/moq-archive` docs, tests, and benches) and add the `0.23` breaking-change note to `rs/moq-archive/MIGRATE.md`.
4. **Tests:** Add unit tests in `rs/moq-archive/src/producer/tests.rs` covering natural broadcast end, `Finisher::finish` (group-boundary and mid-group), partial/unfinished track (`None`), resumed untouched track with prior `end`, already-`.end` prefix, and end-to-end successor handoff via `Config` without duplicate groups.
5. Verify with `quest gate just ci origin/main`.

## Closes

- [#11412](https://github.com/moq-dev/moq/issues/11412)
