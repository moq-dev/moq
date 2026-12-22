# [L] Require an explicit group end on finish and make abort preserve committed frames

## Goal

Unify group termination across Rust (`moq-net`), JS (`@moq/net`), and bindings (`moq-ffi`, `libmoq`, and language wrappers exposing them) into two clean operations:

- **`group.finish(end)`** (renamed from `finish_at(end)`, removing end-less `group.finish()` and `track.write_frame()`): clean whole-group termination writing `GROUP_END(end)` + `FIN`.
- **`group.abort()`**: incomplete/truncated termination ("we don't know what the rest of the group is") that keeps committed frames cached (no immediate eviction), delivers committed frames and closes with bare `FIN` (no `GROUP_END`) on `moq-lite-07+` for browser compatibility, and uses `RESET_STREAM_AT`/reset on older wire versions that cannot distinguish bare `FIN` from `GROUP_END`.

Migrate partial/unknown-end callers (`moq-archive`, `moq-transcode`, and `moq-mux`'s unknown-bound branch) to `group.abort()` so partial groups are never served as whole and no third public finish method is needed.

Non-goals: changing `moq-lite-07` wire framing (bare `FIN` without `GROUP_END` already exists on `lite-07`); touching `moq-e2ee` or `js/e2ee` (deleted by [delete-e2ee](/quest/0.23/delete-e2ee.md)); changing `group.skip()`.

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan` following [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202)):

- ✅ Delete end-less `group::Producer::finish()` and `track::Producer::write_frame(frame)`, rename `group::Producer::finish_at(end)` → `finish(end)`, and give `group::Producer::abort()` non-evicting, bare-`FIN`-without-`GROUP_END` semantics on `moq-lite-07+` (with `RESET_STREAM_AT`/reset on older wire versions) so `moq-archive`, `moq-transcode`, and relays use `abort()` for incomplete groups (rejected: adding a third public `finish_partial()` method; taking `Option<u64>` on `finish`; fabricating a synthetic `GROUP_END` for partial archived groups; keeping `group.finish()` or `track.write_frame()`).

Steps:

1. **Redesign `group::Producer::abort()` in `moq-net` (and mirror in `js/net`)**:
   - Change `abort()` so it means "incomplete group, rest unknown" rather than immediate cache eviction (`abandon()`): committed frames stay cached in `TrackState` under normal `max_age`/budget eviction while still allowing a newer/whole copy or failover route to replace/complete the incomplete group (verify failover, resume, and retry-on-missing-frame semantics against `accounting_model`, `relay_model`, `resume-model`, and `moq-archive` replay tests).
   - On `moq-lite-07+` (`rs/moq-net/src/lite/publisher.rs` and `js/net/src/lite/publisher.ts`), serve committed frames of an aborted group and close the uni stream with bare `FIN` (no `GROUP_END`) so browser `WebTransport` receivers get every committed frame and observe `end() == None` (not whole).
   - On older wire versions that do not distinguish bare `FIN` from `GROUP_END`, deliver committed frames up to the abort offset and close with `RESET_STREAM_AT` (or reset when reliable reset is unavailable) so older peers still learn the group is incomplete.
   - Distinguish dropping an unwritten/errored copy vs aborting a partially committed group where failover/retry semantics require clearing an empty slot.
2. **Migrate partial/unknown-end workspace callers to `group.abort()`**:
   - Update `rs/moq-archive/src/consumer/track.rs:1061`, `rs/moq-transcode/src/rung.rs:230`, and `rs/moq-mux/src/container/producer.rs:1326` from deprecated `group.finish()` to `group.abort()`, preserving `moq-archive`'s `end() == None` replay tests (`rs/moq-archive/src/consumer/tests.rs:409,463`) without fabricating any `GROUP_END`.
3. **Remove deprecated APIs and rename `finish_at(end)` → `finish(end)` across Rust, JS, and FFI**:
   - Rust (`moq-net`): delete public end-less `group::Producer::finish()` and `track::Producer::write_frame()`, rename `group::Producer::finish_at(self, end: u64)` → `finish(self, end: u64)`. Update all workspace crates, benches, examples, and tests (skip `moq-e2ee` if still present before [delete-e2ee](/quest/0.23/delete-e2ee.md) lands, or update only what is needed to keep the workspace compiling).
   - JS (`@moq/net`, `@moq/hang`, `@moq/json`, `@moq/publish`): delete `Group.Producer.finish()` and `Track.Producer.writeFrame()`, rename `Group.Producer.finishAt(end)` → `finish(end)`, mirror the non-evicting `abort()` semantics, update `js/net/api/index.api.md` and all JS callers/tests.
   - FFI & bindings (`moq-ffi`, `libmoq`, Python/Go/Swift/Kotlin/C/C++): apply the same removals and `finish_at` → `finish` rename across every binding and wrapper that exposes them in one PR, update `doc/`, and record the migration in the PR `## Impact` section (leaving `MIGRATE.md` to the release cut, per `sh/migrate.sh` and `RELEASE.md`).
4. **Verify**: `just test resume-model`, `just test accounting-model`, `just test interop --all`, and full `just ci`.

Public API: breaking removal of end-less `group::Producer::finish` and `track::Producer::write_frame`, rename of `group::Producer::finish_at(end)` to `finish(end)`, and semantic update of `group::Producer::abort()` across `moq-net`, `@moq/net`, and all bindings exposing them. Wire: `moq-lite-07+` uses existing bare `FIN` (no `GROUP_END`) for aborted groups with committed frames; older versions use `RESET_STREAM_AT`/reset.

## Related

- [Deprecate end-less group finish and write_frame across timed tracks](/quest/0.22.x/deprecate-group-finish.md) - `0.22.x` additive deprecation and live timed-caller audit
- [Delete moq-e2ee](/quest/0.23/delete-e2ee.md) - removes `moq-e2ee` and `js/e2ee`
- [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202) - motivating group-open CPU investigation

## Migration note

Complete snapshot-style callers that currently use `finish()` cannot move to `abort()` when the method is removed. Before 0.23 deletes it, settle how they signal whole-group completion to existing readers while preserving presentation expiry. Holding until a successor requires reader-side completion support, and `finish(start)` changes expiry semantics.
