# [S] Return an opaque Summary of track end positions from moq_archive::Producer::run

## Goal

Change `moq_archive::Producer::run(self)` in `0.23` to return `Result<Summary>`, an opaque type exposing each recorded track's clean end position (`Option<Position>`) and a `Config` handoff helper for `Config::starts`, so a recorder handing off a live broadcast to a successor does not have to wrap `ObjectStore` and parse on-disk `end` markers.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11412](https://github.com/moq-dev/moq/issues/11412)): ✅ break `Producer::run()` in `0.23` to return an opaque `Summary` with per-track clean end lookup and a `Config` handoff helper, omitting join-point tracking for now (rejected: returning a `Vec` or raw `HashMap`; adding join-point probing via `poll_largest` now; adding a separate additive observer handle in `0.22.x`; closing and letting callers inspect storage).

Implementation:
1. **Opaque `producer::Summary` type:** Define `pub struct Summary` in `rs/moq-archive/src/producer/mod.rs` (re-exported if appropriate) with private storage so future fields (such as initial join points) stay additive:
   - `pub fn end(&self, track: &str) -> Option<Position>`: returns the track's exclusive clean end position written to `<track>/end`, or `None` if the track was not held or stopped without a clean end.
   - `pub fn tracks(&self) -> impl Iterator<Item = (&str, Option<Position>)>`: iterates over every held track's name and clean end position (avoiding a `Vec` return).
   - Handoff helper on `producer::Config` (e.g. `Config::with_starts(self, summary: &Summary) -> Self`): populates `Config::starts` with `end.group` for each track that has a clean `end` position. On a clean group-boundary end (`end.frame == 0`), `end` is exclusive so `end.group` is already the next unrecorded group with zero overlap. On a mid-group `Finisher` seal (`end.frame > 0`), `end.group` re-records that in-progress group from frame 0 in the successor prefix so no trailing frames of the group are lost and the successor stays independently playable (`moq_archive::Consumer` drops timed groups whose first object has `frame_start > 0` and cannot serve frame 0 without it; see `rs/moq-archive/src/consumer/track.rs:484, 803-805`). Callers needing frame-exact inspection read `summary.end(track)` directly.
2. **Return `Result<Summary>` from `Producer::run(self)`:** Cover every completion path consistently:
   - Normal broadcast end: include each held track's clean `end` (including untouched resumed tracks that already held a stored `end`, and `None` for tracks that stopped without finishing).
   - `Finisher::finish`: include each sealed track's written `End::Finish` position (`track.end.unwrap_or(track.reached)`).
   - Expired tracks (`Resumed::Expired`): skipped by `run()` as today, so they are omitted from `Summary` (`summary.end(track)` returns `None`).
   - Already-complete prefix (`.end` already present on `resume::load`): load each stored track's `end` into `Summary` rather than returning an empty summary, so retrying a finished producer still reports its handoff positions.
   - Empty finished prefix (no tracks stored): return an empty `Summary`.
3. **Update callers and migration notes:** Update in-repo callers (`rs/moq-cli/src/archive.rs`, `rs/moq-hls/src/export/archive_tests.rs`, `rs/moq-archive` docs, tests, and benches) and add the breaking-change note to `rs/moq-archive/MIGRATE.md` under `moq-archive`'s next crate version heading (following its existing `## 0.0.25 -> 0.0.26` scheme).
4. **Tests:** Add unit tests in `rs/moq-archive/src/producer/tests.rs` covering natural broadcast end, `Finisher::finish` (group-boundary and mid-group), partial/unfinished track (`None`), resumed untouched track with prior `end`, already-`.end` prefix, and end-to-end successor handoff via `Config` without duplicate groups.
5. Verify with `quest gate just ci origin/main`.

## Related

- [Accept caller-supplied track listings on moq_archive::Producer](/quest/0.23.x/archive-caller-tracks.md) - both edit `Producer::run()` in `rs/moq-archive/src/producer/mod.rs`

## Closes

- [#11412](https://github.com/moq-dev/moq/issues/11412)
