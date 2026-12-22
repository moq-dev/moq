# [M] Deprecate end-less group finish and write_frame across timed tracks

## Goal

Deprecate `group::Producer::finish()` and `track::Producer::write_frame(frame)` across the packages that expose them (Rust `moq-net`, JS `@moq/net`, `moq-ffi`, and any language wrappers exposing them) in favor of explicit `finish_at(end)`, and update remaining in-repo live timed producers and `doc/` so a timed track that knows where the next group starts passes that end right away, and one that can't holds the group until the next append, instead of triggering per-group `SUBSCRIBE_SKIP` control frames. Also deprecate Rust's `group::Producer::abort()` in favor of dropping the writer.

Non-goals: removing the deprecated methods, renaming `finish_at(end)` to `finish(end)`, or changing `group::Producer::abort()` semantics (all deferred to [0.23](/quest/0.23/group-finish-end.md) while `version.json` `phase = "additive"`); fabricating a `GROUP_END` for partial/unknown-end groups in `moq-archive`, `moq-transcode`, or `moq-mux`'s unknown-bound branch; touching `moq-e2ee` or `js/e2ee` (scheduled for deletion in [delete-e2ee](/quest/0.23/delete-e2ee.md)); editing published `MIGRATE.md` sections (rejected by `sh/migrate.sh`); redesigning `Drops` (owned by [Drops frontier](/quest/0.22.x/drops-frontier.md)).

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan` following [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202)):

- Group finish API: ✅ deprecate `group::Producer::finish()` in `0.22.x` pointing to `finish_at(end)`, and in `0.23` remove it and rename `finish_at(end)` → `finish(end)` across Rust, JS, and FFI, having untimed callers pass `start + 1` rather than keeping an end-less footgun for timed tracks (rejected: keeping `group.finish()` permanently for untimed/final groups; keeping `finish_at(end)` as the permanent name).
- `track::Producer::write_frame(frame)`: ✅ deprecate in `0.22.x` and delete in `0.23`, since it is only a single-frame-per-group wrapper that hides the end-less `finish()` footgun (rejected: keeping `track.write_frame` unchanged; adding a `write_frame_until` replacement).
- Incomplete/partial groups (`end: None`): ✅ add no third public method (`finish_partial`) and never fabricate a `GROUP_END` for partial groups; instead, in `0.23` ([group-finish-end](/quest/0.23/group-finish-end.md)), redesign giving up a group (dropping the writer in Rust, `abort()` elsewhere) to keep committed frames cached and close with bare `FIN` (no `GROUP_END`) on `moq-lite-07+` (for browser support) or `RESET_STREAM_AT`/reset on older wire versions. During `0.22.x`, keep `moq-archive`, `moq-transcode`, and `moq-mux`'s unknown-bound branch on deprecated `group.finish()` with `#[expect(deprecated, reason = "...")]` so `0.22.x` neither fabricates `GROUP_END` nor changes `abort()` semantics in a patch release (rejected: adding public `group::Producer::finish_partial(self)`; changing `finish` to accept `Option<u64>`; passing synthetic ends in `moq-archive`).

Decided 2026-12-21 (maintainer, repository audit): ✅ tell producers to finish with a known end right away, and hold a group open only when its end can't be known (rejected: holding every live group until the next append, as first planned). Holding one-frame groups cost 7% more relay CPU on `chat` and 5% on `fanout` and ended each group a frame later, while a known end saved 2 to 3% ([profiles](https://github.com/moq-dev/moq/issues/12928)). An end is known only when the producer sets the next group's start itself, such as `start + 1` on an untimed track or timestamps computed from a fixed cadence. A frame duration beside captured timestamps isn't enough: a late next group leaves a gap that still costs a `SUBSCRIBE_SKIP`, and an early one starts inside the declared span and is refused.

Decided 2026-12-21 (maintainer, repository audit): ✅ leave `libmoq` alone, since 0.22 is its [final line](/quest/0.24/c-retire.md) (rejected: mirroring the deprecation there).

Context from the 2026-12-21 audit:

- Media/JSON timed producers that keep a group open until its successor (`rs/moq-mux/src/container/producer.rs:1322,1345` via `settle` → `finish_closing`, `rs/moq-json/src/state.rs:251` when `keep_open` is true, `rs/moq-stats/src/produce.rs:684`, `js/hang/src/container/legacy.ts:399`, `js/json/src/window/producer.ts:152`, `js/json/src/snapshot/producer.ts:154` when deltas are enabled) already call `finish_at(next_start)`.
- Live timed producers still calling end-less `group.finish()` or `track.write_frame(frame)`: `rs/moq-json/src/state.rs:258-261` (`keep_open == false`), `js/json/src/snapshot/producer.ts:160-163` (deltas off), `js/publish/src/video/thumbnail.ts`, `rs/moq-mux/src/container/ts/si.rs`, and `rs/moq-tokio/examples/chat.rs`.
- Partial/unknown-end callers that intentionally must not fabricate `GROUP_END` (`rs/moq-archive/src/consumer/track.rs:1061`, `rs/moq-transcode/src/rung.rs:230`, and `rs/moq-mux/src/container/producer.rs:1325-1327` when `crate::start::end` returns `None`): keep on `group.finish()` in `0.22.x` until `0.23` migrates them to dropping the writer.
- Calling end-less `group.finish()` (or `finish_at(latest)` on an intermediate live group) leaves `[prev_end, next_start)` uncovered by `GROUP_END`, causing an extra `SUBSCRIBE_SKIP` control frame and `Drops` churn on every group and every relay hop (~105k extra instructions/group on `main` in the `#11202` probe).

Steps:

1. **Additive deprecations across the packages that expose these methods** (skip `moq-e2ee` and `js/e2ee`, which lack `finish_at`/`write_frame` and are deleted by [delete-e2ee](/quest/0.23/delete-e2ee.md)):
   - Mark `group::Producer::finish` (`rs/moq-net/src/model/group.rs`) and `track::Producer::write_frame` (`rs/moq-net/src/model/track/producer.rs`) `#[deprecated(note = "...")]` pointing callers to `finish_at(end)` (the known end, `next.start` when only the next group tells, `latest` for final groups, or `start + 1` on untimed tracks).
   - Mark Rust's `group::Producer::abort` `#[deprecated]` too, pointing to dropping the writer, which does the same today. `0.23` removes it (decided 2026-12-21, maintainer, repository audit). JS and the bindings keep `abort()`, so don't deprecate it there.
   - Mirror `@deprecated` JSDoc tags in `js/net/src/group.ts` and `js/net/src/track.ts`, updating `js/net/api/index.api.md`.
   - Mirror deprecations in `rs/moq-ffi/src/producer.rs` and any Python/Go/Swift/Kotlin/C++ wrappers that actually expose `group.finish()` or `track.write_frame()`.
2. **Audit and fix live timed callers, examples, and `doc/`**:
   - Update live timed producers (`rs/moq-json/src/state.rs:258-261`, `js/json/src/snapshot/producer.ts:160-163`, `js/publish/src/video/thumbnail.ts`, `rs/moq-mux/src/container/ts/si.rs`, `rs/moq-tokio/examples/chat.rs`, `rs/hang/examples/video.rs`) to pass each live group's end as soon as it is known, else hold it until the next append and close it with `finish_at(next.start)` (so `GROUP_END` covers `[t_i, t_{i+1})` with zero `SUBSCRIBE_SKIP`), using `finish_at(latest)` only for the final group when the track ends and `finish_at(start + 1)` on untimed tracks.
   - Keep `rs/moq-archive/src/consumer/track.rs:1061`, `rs/moq-transcode/src/rung.rs:230`, and `rs/moq-mux/src/container/producer.rs:1326` on `group.finish()` in `0.22.x` with `#[expect(deprecated, reason = "drops the writer instead in 0.23")]` so partial/unknown-end groups are never falsely declared whole.
   - Update `doc/` examples to show a known end first and `finish_at(next_start)` as the fallback; do **not** edit published `MIGRATE.md` sections (`sh/migrate.sh` forbids editing published sections; record the migration note in the PR `## Impact` section for the release cut instead).
   - Use `#[expect(deprecated, reason = "...")]` only where tests deliberately cover the deprecated shim until `0.23`.
3. **Verify**: `just api-diff --deny` (strictly additive deprecations only), `just test interop --all`, and full `just ci`.

Public API: additive deprecations of `group::Producer::finish` and `track::Producer::write_frame` across `moq-net`, `@moq/net`, and FFI/bindings that expose them, and of Rust's `group::Producer::abort`. Wire: none.

## Related

- [Require an explicit group end on finish and make dropping a group keep its frames](/quest/0.23/group-finish-end.md) - `0.23` removal of `group.finish()`/`track.write_frame()`, rename of `finish_at(end)` → `finish(end)`, and non-evicting drop
- [Delete moq-e2ee](/quest/0.23/delete-e2ee.md) - deletes `moq-e2ee` and `js/e2ee`, which this quest intentionally leaves untouched
- [Collapse punctured live-track drops into a monotonic frontier](/quest/0.22.x/drops-frontier.md) - keeps `Drops` O(1) even when external peers still send sparse skips
- [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202) - group-open CPU investigation that surfaced the sparse-skip penalty
