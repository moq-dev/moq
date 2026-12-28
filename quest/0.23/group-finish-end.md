# [L] Require an explicit group end on finish and make dropping a group keep its frames

## Goal

Unify group termination across Rust (`moq-net`), JS (`@moq/net`), and bindings (`moq-ffi` and language wrappers exposing them) into one method and what happens without it:

- **`group.finish(end)`** (renamed from `finish_at(end)`, removing end-less `group.finish()` and `track.write_frame()`): clean whole-group termination writing `GROUP_END(end)` + `FIN`.
- **Dropping the writer** without finishing: incomplete/truncated termination ("we don't know what the rest of the group is") that keeps committed frames cached (no immediate eviction), delivers committed frames and closes with bare `FIN` (no `GROUP_END`) on `moq-lite-07+` for browser compatibility, and uses `RESET_STREAM_AT`/reset on older wire versions that cannot distinguish bare `FIN` from `GROUP_END`.

Migrate partial/unknown-end callers (`moq-archive`, `moq-transcode`, and `moq-mux`'s unknown-bound branch) to dropping the writer, so partial groups are never served as whole and no third public finish method is needed. Rust loses `group::Producer::abort()`. JS and the bindings keep `abort()` as the explicit form of dropping, since garbage collection can't be relied on to run.

Non-goals: changing `moq-lite-07` wire framing (bare `FIN` without `GROUP_END` already exists on `lite-07`); changing `group.skip()`.

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan` following [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202)):

- ✅ Delete end-less `group::Producer::finish()` and `track::Producer::write_frame(frame)`, rename `group::Producer::finish_at(end)` → `finish(end)`, and give `group::Producer::abort()` non-evicting, bare-`FIN`-without-`GROUP_END` semantics on `moq-lite-07+` (with `RESET_STREAM_AT`/reset on older wire versions) so `moq-archive`, `moq-transcode`, and relays use `abort()` for incomplete groups (rejected: adding a third public `finish_partial()` method; taking `Option<u64>` on `finish`; fabricating a synthetic `GROUP_END` for partial archived groups; keeping `group.finish()` or `track.write_frame()`).

Decided 2026-12-21 (maintainer, repository audit): ✅ replace Rust's `group::Producer::abort()` with dropping the writer, which takes the non-evicting semantics above, and expose no way to cancel a group's readers (rejected: dropping still cancels while `abort()` keeps frames; an explicit cancel in every language). Below, `abort()` means dropping in Rust and the explicit call elsewhere.

Note 2026-12-22 (maintainer, 0.22 release audit): for snapshots read whole (catalogs, TS SI tables, thumbnails), we do not need to hold them open until the next snapshot; consider a frame duration or max group duration on snapshots instead of inventing a separate "complete, next start unknown" API.

Until then, `0.22.x` closes these snapshots with the deprecated `finish()` as soon as they are written ([moq-dev/moq#12885](https://github.com/moq-dev/moq/pull/12885)): JSON with deltas off (both catalogs, Rust and JS), the MSF catalog, TS SI tables, browser thumbnails and GStreamer opaque pads. Holding each open until the next append left a fetch of a quiet catalog, and TS export's SI tables, waiting for an end that never came, and `finish_at(latest)` makes later time seeks and delayed joins pass the snapshot by.

Steps:

1. **Redesign giving up a group in `moq-net` (and mirror in `js/net`)**:
   - Delete `group::Producer::abort()` and give `Drop` its new meaning. Check each place that drops a writer early, such as on `?`, since its readers now keep the frames instead of being cancelled.
   - `abort()` means "incomplete group, rest unknown" rather than immediate cache eviction (`abandon()`): committed frames of a `first_frame == 0` dropped/aborted group stay retained in `GroupCache` as `Incomplete` (`end() == None`, bare `FIN`) under normal shard budget and `max_age` eviction (never acting as a proven `GROUP_END` boundary, and replaceable atomically by a `Complete` copy from a failover route, matching [group-cache.md](/quest/0.23/moq-net-redesign/group-cache.md) and the updated `AGENTS.md`). Verify failover, `GroupCache` upgrade, and `moq-archive` `end() == None` replay tests.
   - On `moq-lite-07+` (`rs/moq-net/src/lite/publisher.rs` and `js/net/src/lite/publisher.ts`), serve committed frames of an aborted group and close the uni stream with bare `FIN` (no `GROUP_END`) so browser `WebTransport` receivers get every committed frame and observe `end() == None` (not whole).
   - On older wire versions that do not distinguish bare `FIN` from `GROUP_END`, deliver committed frames up to the abort offset and close with `RESET_STREAM_AT` (or reset when reliable reset is unavailable) so older peers still learn the group is incomplete.
   - Distinguish dropping an unwritten/errored copy vs aborting a partially committed group where failover/retry semantics require clearing an empty slot.
2. **Migrate partial/unknown-end workspace callers to dropping the writer**:
   - Update `rs/moq-archive/src/consumer/track.rs:1061`, `rs/moq-transcode/src/rung.rs:230`, and `rs/moq-mux/src/container/producer.rs:1326` from deprecated `group.finish()` to dropping the writer, preserving `moq-archive`'s `end() == None` replay tests (`a_fetch_during_refresh_waits_for_the_live_groups_end` and `a_fetch_fills_the_shed_head_of_an_open_group` in `rs/moq-archive/src/consumer/tests.rs`) without fabricating any `GROUP_END`.
3. **Remove deprecated APIs and rename `finish_at(end)` → `finish(end)` across Rust, JS, and FFI**:
   - Rust (`moq-net`): delete public end-less `group::Producer::finish()` and `track::Producer::write_frame()`, rename `group::Producer::finish_at(self, end: u64)` → `finish(self, end: u64)`. Update all workspace crates, benches, examples, and tests.
   - JS (`@moq/net`, `@moq/hang`, `@moq/json`, `@moq/publish`): delete `Group.Producer.finish()` and `Track.Producer.writeFrame()`, rename `Group.Producer.finishAt(end)` → `finish(end)`, mirror the non-evicting `abort()` semantics, update `js/net/api/index.api.md` and all JS callers/tests.
   - FFI & bindings (`moq-ffi`, Python/Go/Swift/Kotlin/C/C++; [`libmoq`](/quest/parked/c-retire.md) keeps its C signatures, as below): apply the same removals and `finish_at` → `finish` rename across every binding and wrapper that exposes them in one PR, update `doc/`, and record the migration in the PR `## Impact` section (leaving `MIGRATE.md` to the release cut, per `sh/migrate.sh` and `RELEASE.md`).
   - `libmoq` (`rs/libmoq/src/publish.rs`), where no C signature changes:
     - `moq_publish_group_finish` and `moq_publish_track_frame` get no end from C, so call `finish(start + 1)` on a scale-less track and drop the writer on a timed one. Never invent a timed end.
     - `moq_publish_group_abort` already amounts to dropping the writer, so its readers now get the frames written and an incomplete end instead of a cancel. Update its doc comment and `raw_track_reads_past_an_aborted_group`, and record the change for its next patch.
4. **Verify**: `just test resume-model`, `just test accounting-model`, `just test interop --all`, and full `just ci`.

Public API: breaking removal of end-less `group::Producer::finish`, `track::Producer::write_frame` and Rust's `group::Producer::abort`, rename of `group::Producer::finish_at(end)` to `finish(end)`, and new semantics for dropping a Rust group writer and for `abort()` in `@moq/net` and the bindings. Wire: `moq-lite-07+` uses existing bare `FIN` (no `GROUP_END`) for aborted groups with committed frames; older versions use `RESET_STREAM_AT`/reset.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - lands the redesigned `rs/moq-net` group termination core so workspace callers and bindings migrate once
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - lands the redesigned `js/net` group termination surface before migrating JS callers

## Related

- [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202) - motivating group-open CPU investigation
