# [M] Publish a helper that moves a clock timestamp past the newest group

## Goal

An app that stamps groups from a clock can ask its track for a timestamp the next append accepts: the one it has, or the first tick after everything the track holds. The helper is public in Rust and JS and mirrored in the bindings, and it logs a warning when it moves a timestamp, because that means the track's timescale is too coarse for how often the app writes.

A plain append still refuses a repeated or earlier group start, but its error names the newest start and the fix instead of "frame timestamp doesn't fit its track".

Non-goals: letting two groups share a start; the `MoqError` variants, which [ffi-refused-error](/quest/0.23/ffi-refused-error.md) adds in `0.23`.

## Plan

Decided 2026-12-22 (maintainer): ✅ publish our private "at this time, or one tick after the newest" helper, warning when it moves a timestamp, and keep the plain append strict with a clearer error naming the newest start (rejected: letting two groups share a start, since the start is a group's name on `moq-lite-07` and that would be a wire change; always moving the timestamp silently).

Only group starts must be unique. Frames inside one group may share a timestamp, and an end marker may have zero duration, meaning it ends at the last frame's timestamp. Keep both, and test both.

### The helper

- `track::Producer::at_or_after(timestamp) -> Result<Timestamp>` in `moq-net` and `atOrAfter` on `@moq/net`'s track producer. It returns a timestamp rather than appending, because its callers stamp two catalog tracks alike or hand the time to a JSON producer.
- Move to the lowest start an append accepts, computed under the track's lock from the same state the append checks: past the newest group, its latest frame, its finished span, any earlier append, and any starts declared skipped. Today's Rust helper (`next` in `rs/moq-mux/src/start.rs`) only passes the newest group's start, so a clock that steps back between that start and the group's latest frame is still refused.
- A timestamp that already fits comes back unchanged. One of the wrong kind for the track, or an untimed track, whose keys are names rather than times, is refused.
- Warn on the first move per track, naming the track, its timescale, and both timestamps, then log later moves at debug so a busy writer does not flood the log.
- **Rust callers:** catalogs, `container::Producer::timestamp`, and TS service information use it. `resume` and `before` in `start.rs` place media deliberately, not from a clock, so they keep quiet arithmetic and must not warn.
- **JS callers:** `@moq/json` already exports a similar `next`. Deprecate it in favor of `atOrAfter`, and drop its `noteEdit` map, which only tracks the newest group's latest edit that the track already knows. The deprecated function keeps returning an untimed timestamp, or one whose track has no timescale yet, unchanged.
- **Bindings:** expose it on `MoqTrackProducer` and, because a JSON producer takes over its track handle, on the JSON snapshot and window producers, through matching methods on `moq-json`'s. Mirror it in every wrapper (not `rs/libmoq`, whose C API is being [replaced](/quest/0.23/c/README.md)), and use it in the docs that stamp from a clock.

### The error

- Add one variant to the non-exhaustive `moq_net::Error` for a local write whose timestamp its track refuses, wrapping a non-exhaustive enum: a repeated or earlier start (with the start, the newest start, and the lowest start accepted), a timestamp on an untimed track, none on a timed one, and one the timescale cannot hold. Each message names the fix.
- It maps to the same `TIMESTAMP_MISMATCH` stream code, so the wire, `MoqProtocolKind`, and `retry()` do not change. In JS, use subclasses or messages of `Errors.TimestampMismatch`, so `instanceof` checks keep working.
- Only local writes raise it. A peer's bad timestamp, on ingest or in a reset, stays `StreamError::TimestampMismatch`, or `0.23`'s binding error would blame the app for it.
- In `0.22.x` the bindings still report `Protocol`, but put the new message in its `message`.

Cover with a property test that what the helper returns is accepted by the next append for any prior groups, frames, ends, and drops (on a track with no final end), in Rust and JS from shared cases. Run `just api-diff --deny` and `just test interop --all`.

Public API: additive `at_or_after` in `moq-net`, `moq-json`, `@moq/net`, and the bindings; one new `moq_net::Error` variant replaces `Stream(TimestampMismatch)` for refused local writes; `@moq/json`'s `next` deprecated. Wire: none.

## Related

- [#12934](https://github.com/moq-dev/moq/issues/12934) - this covers the timestamp half
- [moq-ffi MoqError variants for refused connects and invalid local writes](/quest/0.23/ffi-refused-error.md) - turns the new error into its own binding error and closes the issue
- [Require an explicit group end on finish](/quest/0.23/group-finish-end.md) - a finished end also bounds the next start
