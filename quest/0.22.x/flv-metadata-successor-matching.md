# [S] Match FLV successor renditions using catalog metadata

## Goal

Without adding a catalog wire or schema field, improve FLV/RTMP multi-track and single-track successor matching (`replace_ended` from [moq-dev/moq#13032](https://github.com/moq-dev/moq/pull/13032)) to match on existing catalog metadata (`lang` and `label` for audio, `label` then nearest resolution for video) and define when to switch if a better match appears later, so multitrack exports do not swap tracks and single-track exports do not stay stuck on a low rung.

## Plan

Decided 2026-12-22 (afk, /quest-afk): ✅ Plan metadata-based FLV successor matching now with no catalog schema change (rejected: closing until a real multi-rendition switch hits it; auto-picking a catalog `replaces` wire field without maintainer sign-off).

Background: [moq-dev/moq#13032](https://github.com/moq-dev/moq/pull/13032) rewrites `replace_lost` (`rs/moq-mux/src/container/flv/export.rs:670`) into `replace_ended` so cleanly ended tracks (such as tracks replaced by `Producer::reconfigure` at `rs/moq-mux/src/container/producer.rs:602,629`) continue on a non-overlapping successor rendition. Because `replace_ended` iterates bound tracks in index order and picks the first eligible rendition from `listed.{video,audio}.ranked()`, two bugs occur when several renditions reconfigure together:
- **Swapped tracks**: a multitrack FLV/RTMP export with 360p as track 0 and 720p as track 1 (or `"en"` as audio track 0 and `"es"` as audio track 1) hands track 0 the highest-ranked new rendition, swapping the two tracks.
- **Stuck on a low rung**: if a ladder's new 360p rendition delivers media before the new 1080p rendition is listed, a single-track export commits to 360p and never moves back up once 1080p appears.

Guidance:

1. **Snapshot ended track metadata on `FlvTrack`** (`rs/moq-mux/src/container/flv/export.rs:195-245`):
   - Retain audio metadata (`lang` and `label` from `rs/hang/src/catalog/audio/mod.rs:127,132`) on `FlvTrack` when bound and on catalog updates, alongside video metadata (`label`, `coded_width`, `coded_height` from `rs/hang/src/catalog/video/mod.rs:268,283-286`), so each track's prior identity remains available after the old rendition leaves the catalog.
   - For single-track video, remember the track's target resolution / pre-reconfigure rank tier so the exporter knows when a chosen successor is a lower-rung fallback.
2. **Metadata-aware successor assignment in `replace_ended`**:
   - Keep [moq-dev/moq#13032](https://github.com/moq-dev/moq/pull/13032)'s same-codec preference (`changed` last) and non-overlapping `Trial`/`alongside` verification intact, and apply the same matching rules to both `Read::Finished` and `Read::Lost` (keeping `Read::Lost` same-codec-only).
   - **Audio matching priority**: match on `(lang, label)` first (exact `lang` + `label`, then exact `lang`, then exact `label`), falling back to `ranked()` order only when metadata is absent or no candidate matches.
   - **Video matching priority**: match on exact `label` when present; otherwise, in multitrack mode match by nearest coded resolution (`coded_width` x `coded_height`, e.g., minimizing area ratio / pixel-dimension distance with `ranked()` as tie-breaker), and in single-track mode prefer exact `label` if present else `ranked()` best first.
   - **Avoid swaps with both ended and still-live tracks in multitrack mode**:
     - Match all currently ended tracks of a kind against the eligible candidate pool together (assigning highest-affinity pairs, such as exact metadata matches and closest resolution pairs, before lower-priority fallbacks) rather than greedily letting track 0 claim another ended track's exact match.
     - Never assign a candidate to an ended track if that candidate's metadata (`lang`/`label` for audio, or `label` / strictly closer resolution for video) matches a still-live track better than the ended track: `Producer::reconfigure` lists a live track's successor before finishing the old track, so guarding against still-live tracks stops a previously retired track from stealing a reconfiguring sibling's successor.
     - In multitrack mode, when an ended track carries explicit identifying metadata (`lang` or `label` for audio, or `label` for video) and no eligible candidate matches it, leave that ended track unfilled rather than falling back to an unrelated `ranked()` rendition.
3. **Define upgrade behavior when a better match appears later**:
   - While a track is still in `Trial` (before its first successor frame is emitted), re-evaluate candidates on each `update_catalog` using the metadata score so a better match arriving before media immediately supersedes the trial.
   - Once a single-track video export has already committed to a fallback successor ranked/sized strictly below its pre-reconfigure target (mark it as a fallback), allow a subsequent `update_catalog` that introduces a newly listed same-codec rendition strictly closer to / matching the prior target (and not in `replaced` or `alongside`) to start a `Trial` switch onto that better rendition at its next non-overlapping keyframe with a fresh sequence header.
   - Clear the fallback marker once the track reaches its target tier (or once no higher-rung candidates remain from the prior ladder) and never downgrade a live track or re-trial a rendition in `replaced`/`alongside`, preventing oscillation.
4. **Tests** (`rs/moq-mux/src/container/flv/export.rs` / `export_test.rs`):
   - Multitrack video (360p track 0, 720p track 1) reconfiguring together: track 0 continues on new 360p and track 1 on new 720p, both with `label` set and unlabeled (nearest resolution).
   - Multitrack audio (`en` track 0, `es` track 1) reconfiguring together: each track stays on its own `lang`/`label` without swapping.
   - Multitrack retired-track guard: `en` (track 0) ends for good, then `es` (track 1) reconfigures (`es.1` listed before `es` finishes); verify track 0 stays ended without stealing `es.1` and track 1 continues on `es.1` (and the equivalent case where a retired 360p track does not steal a reconfiguring 720p track's successor).
   - Single-track video where new 360p delivers frames before new 1080p is listed: export continues immediately on 360p, then upgrades to 1080p under a new sequence header once 1080p appears and delivers frames past the last emitted timestamp, with monotonic timestamps and no dropped/duplicated tags.
   - Negative test: a pre-existing parallel rendition does not cause an unwanted switch or thrashing.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13032](https://github.com/moq-dev/moq/pull/13032) merges to `main` (rewrites `replace_lost` into `replace_ended` and adds `Trial`/`alongside` in `rs/moq-mux/src/container/flv/export.rs`); check `gh pr view 13032 -R moq-dev/moq --json state`.

## Closes

- [#13052](https://github.com/moq-dev/moq/issues/13052)
