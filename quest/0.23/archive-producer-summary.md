# [S] Return an opaque Summary of track end positions from moq_archive::Producer::run

## Goal

In `0.23`, change `moq_archive::Producer::run(self)` to return `Result<Summary>`. The opaque `Summary` lets the host hand clean end positions to a successor through `Config::starts` and distinguish tracks the object store refused from tracks whose source dropped mid-run, without wrapping `ObjectStore` or parsing logs or stored markers.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11412](https://github.com/moq-dev/moq/issues/11412)): ✅ break `Producer::run()` in `0.23` to return an opaque `Summary` with per-track clean end lookup and a `Config` handoff helper, omitting join-point tracking for now (rejected: returning a `Vec` or raw `HashMap`; adding join-point probing via `poll_largest` now; adding a separate additive observer handle in `0.22.x`; closing and letting callers inspect storage).

Decided 2026-12-27 (afk-unsure, /quest-afk): Report refused track names only when `run` returns its `0.23` summary. This keeps the clean-end API intact and lets the host flag a partial recording. A separate live handle for immediate alerts or restarts during long recordings is outside this quest. Confirm that scope with `/quest-back` before landing the plan. The decision against a `0.22.x` observer stands.

Build on [#14385](https://github.com/moq-dev/moq/pull/14385) (open on 2026-12-27), which isolates a store refusal to one track. Preserve its sealing rules. The broadcast's `.end` means the prefix is sealed and can coexist with refused tracks. Keep the wire and storage formats unchanged.

Implementation:
1. **Opaque `producer::Summary` type:** Define `pub struct Summary` in `rs/moq-archive/src/producer/mod.rs` (re-exported if appropriate) with private storage so future fields (such as initial join points) stay additive:
   - `pub fn end(&self, track: &str) -> Option<Position>`: returns the track's exclusive clean end position written to `<track>/end`, or `None` if the track was not held or stopped without a clean end.
   - `pub fn tracks(&self) -> impl Iterator<Item = (&str, Option<Position>)>`: iterates over every held track's name and clean end position (avoiding a `Vec` return).
   - `pub fn refused(&self) -> impl Iterator<Item = &str>` yields the name of each track the store refused during this run exactly once, even after a re-add or explicit finish. A refused track has `end(name) == None` and contributes no handoff position. It appears in `tracks()` only if the prefix holds it. A dropped source or refused subscription alone never adds a name to `refused()`.
   - Document that a dropped run or one returning `Err` yields no summary. A retry cannot recover those refusals and may seal a previously refused track at its last stored position. An empty `refused()` says nothing about earlier runs.
   - Handoff helper on `producer::Config` (e.g. `Config::with_starts(self, summary: &Summary) -> Self`): populates `Config::starts` with `end.group` for each track that has a clean `end` position. On a clean group-boundary end (`end.frame == 0`), `end` is exclusive so `end.group` is already the next unrecorded group with zero overlap. On a mid-group `Finisher` seal (`end.frame > 0`), `end.group` re-records that in-progress group from frame 0 in the successor prefix so no trailing frames of the group are lost and the successor stays independently playable (`moq_archive::Consumer` drops timed groups whose first object has `frame_start > 0` and cannot serve frame 0 without it; see `rs/moq-archive/src/consumer/track.rs:484, 803-805`). Callers needing frame-exact inspection read `summary.end(track)` directly.
2. **Return `Result<Summary>` from `Producer::run(self)`:** Cover every completion path consistently:
   - Normal broadcast end: include each held track's clean `end` (including untouched resumed tracks that already held a stored `end`, and `None` for tracks that stopped without finishing).
   - Carry one private outcome per name from `track::record` through sealing. Preserve `Held::Refused` even when the initial `.info` write failed and `Recorded.held` would discard it. Keep that name separate from the decision about whether the prefix holds any tracks.
   - On natural completion and `Finisher::finish`, report a clean end only after preserving, writing or verifying the marker. A requested finish seals an unfinished track at its last stored position. A refused `<track>/end` write makes the track refused even if the source finished cleanly or the finisher supplied a position.
   - Use the track-local stop reported by the recorder or marker writer. Never match on errors or infer refusal from a missing marker. Failed refreshes and DVR pruning only log warnings. Recording-wide failures, including conflicts and a failed broadcast `.end` write, still return `Err`.
   - Expired tracks (`Resumed::Expired`): skipped by `run()` as today, so they are omitted from `Summary` (`summary.end(track)` returns `None`).
   - Already-complete prefix (`.end` already present on `resume::load`): load held tracks and their stored ends for handoff. Return an empty `refused()` because the prefix does not record why an end is missing.
   - With no stored tracks, leave the prefix unsealed and return empty `tracks()`. Return any refused names even here, so the host can distinguish an empty broadcast from one where every initial write failed.
3. **Update callers and migration notes:** Update in-repo callers (`rs/moq-cli/src/archive.rs`, `rs/moq-hls/src/export/archive_tests.rs`, `rs/moq-archive` docs, tests, and benches) and add the breaking-change note to `rs/moq-archive/MIGRATE.md` under `moq-archive`'s next crate version heading (following its existing `## 0.0.25 -> 0.0.26` scheme).
4. **Tests:** Add unit tests in `rs/moq-archive/src/producer/tests.rs` covering natural broadcast end, `Finisher::finish` (group-boundary and mid-group), partial/unfinished track (`None`), resumed untouched track with prior `end`, already-`.end` prefix, and end-to-end successor handoff via `Config` without duplicate groups.
   - Refuse initial `.info`, media and final `end` writes in turn alongside a clean track. Check both natural completion and requested finish, including re-add. Only the refused name appears once in `refused()` and only the clean track supplies a start. Compare to a source drop with no end and no refusal.
   - Check all initial writes refused, reopening a sealed partial prefix, and nonfatal refresh and prune failures. After a media refusal followed by a failed broadcast marker, expect `Err`, then retry with a finisher and check that the earlier refusal is absent.
5. Verify with `quest gate just ci origin/main`.

## Related

- [Accept caller-supplied track listings on moq_archive::Producer](/quest/0.23/archive-caller-tracks.md) - both edit `Producer::run()` in `rs/moq-archive/src/producer/mod.rs`

## Closes

- [#11412](https://github.com/moq-dev/moq/issues/11412)
- [#14516](https://github.com/moq-dev/moq/issues/14516)
