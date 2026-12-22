# [M] Publish a helper that moves a clock timestamp past the newest group

## Goal

An app that stamps groups from a clock can ask its track for a timestamp the next append accepts: the one it has, or the first tick after everything the track holds. The helper is public in Rust and JS and mirrored in the bindings, and it logs a warning when it moves a timestamp, because that means the track's timescale is too coarse for how often the app writes.

In JS, a refused plain append's `Errors.TimestampMismatch` message also names the newest start and `atOrAfter`.

Non-goals: letting two groups share a start; replacing Rust's `Error::Stream(StreamError::TimestampMismatch)` with a dedicated local `moq_net::Error` variant (which would silently break `0.22` callers matching the documented variant or `Error::stream()`) or adding the `MoqError` variants, both of which [ffi-refused-error](/quest/0.23/ffi-refused-error.md) ships in `0.23`.

## Plan

Decided 2026-12-22 (maintainer): ✅ expose `at_or_after` returning a timestamp (strictly past the newest group's latest frame and at or past its declared end, warning once per track on a coarse timescale), and keep plain appends strict with a clearer error naming the newest start and the fix (rejected: an append-style helper on the producer; letting two groups share a start, since the start is a group's name on `moq-lite-07` and that would be a wire change; always moving the timestamp silently).

Only group starts must be unique. Frames inside one group may share a timestamp, and an end marker may have zero duration, meaning it ends at the last frame's timestamp. Keep both, and test both.

### The helper

- `track::Producer::at_or_after(timestamp) -> Result<Timestamp>` in `moq-net` and `atOrAfter` on `@moq/net`'s track producer. It returns a timestamp rather than appending, because its callers stamp two catalog tracks alike or hand the time to a JSON producer.
- Move to the lowest start an append accepts, computed under the track's lock from the same state the append checks (`rs/moq-net/src/model/track/spans.rs:180`): strictly past the newest group's start and latest frame, at or past its declared finished end, and past any earlier append or starts declared skipped. Today's Rust helper (`next` in `rs/moq-mux/src/start.rs`) only passes the newest group's start, so a clock that steps back between that start and the group's latest frame is still refused.
- A timestamp that already fits comes back unchanged. One of the wrong kind for the track, or an untimed track, whose keys are names rather than times, is refused.
- Warn on the first move per track, naming the track, its timescale, and both timestamps, then log later moves at debug so a busy writer does not flood the log.
- **Rust callers:** catalogs, `container::Producer::timestamp`, and TS service information use it. `resume` and `before` in `start.rs` place media deliberately, not from a clock, so they keep quiet arithmetic and must not warn.
- **JS callers:** `@moq/json` already exports a similar `next`. Deprecate it in favor of `atOrAfter`, and drop its `noteEdit` map, which only tracks the newest group's latest edit that the track already knows. The deprecated function keeps returning an untimed timestamp, or one whose track has no timescale yet, unchanged.
- **Bindings:** expose it on `MoqTrackProducer` and, because a JSON producer takes over its track handle, on the JSON snapshot and window producers, through matching methods on `moq-json`'s. Mirror it in every wrapper (not `rs/libmoq`, whose C API is being [replaced](/quest/0.23/c/README.md)), and use it in the docs that stamp from a clock.

### Error compatibility in `0.22.x`

- Keep Rust's `moq_net::Error::Stream(StreamError::TimestampMismatch)` unchanged in `0.22.x` so callers matching the documented variant (`rs/moq-json/MIGRATE.md:13`, `rs/moq-net/MIGRATE.md:59,345,369`), checking `Error::stream()` (`rs/moq-net/src/error.rs:465`), or reading `libmoq`'s `protocol_of_net` (`rs/libmoq/src/error.rs:473-480`) are not silently broken in a patch release. The dedicated local `moq_net::Error` variant carrying the refused/newest start and fix lands in `0.23` with [ffi-refused-error](/quest/0.23/ffi-refused-error.md).
- In JS (`@moq/net`), improve the message on `Errors.TimestampMismatch` for refused local writes to name the newest start and `atOrAfter` while keeping `instanceof Errors.TimestampMismatch` intact.

Cover with a property test that what the helper returns is accepted by the next append for any prior groups, frames, ends (including starting exactly at a declared end), and drops (on a track with no final end), in Rust and JS from shared cases. Run `just api-diff --deny` and `just test interop --all`.

Public API: additive `at_or_after` in `moq-net`, `moq-json`, `@moq/net`, and the bindings; `@moq/json`'s `next` deprecated. Wire: none.

## Related

- [#12934](https://github.com/moq-dev/moq/issues/12934) - this covers the `0.22.x` timestamp helper half
- [moq-ffi MoqError variants for refused connects and invalid local writes](/quest/0.23/ffi-refused-error.md) - swaps Rust's local write error to a dedicated variant, adds the binding error variants, and closes the issue
- [Require an explicit group end on finish](/quest/0.23/group-finish-end.md) - a finished end also bounds the next start
