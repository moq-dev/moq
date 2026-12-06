# [XS] Clean up stale producer abort(err) text after #10616

## Goal

Remove every remaining stale reference to deleted track/datagram producer `abort(err)` and `abort_handle` left after [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) across Unreleased changelogs, `Error::Dropped` docs/messages, Go wrapper docs, FFI test comments, and `doc/concept/moq-lite.md`.

Non-goals: changing runtime behavior or error variants, or editing `MIGRATE.md` / `migrate-0.22/` files already owned by [moq-dev/moq#10757](https://github.com/moq-dev/moq/pull/10757).

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10766](https://github.com/moq-dev/moq/issues/10766)): ✅ clean all remaining stale `abort(err)` / `abort_handle` text left after [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616).

Culprit: [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) deleted track and datagram producer `abort(err)` and `abort_handle` (leaving drop / `close()` as the only way to stop an unfinished track) but left stale prose and user-visible error text behind.

Sites verified at `c945b3832f` (re-grep `abort_handle`, `without a finish or abort`, and `without finishing or aborting` on the head in case more exist):

- `rs/moq-net/CHANGELOG.md`: remove the Unreleased `track::Producer::abort_handle` / `track::AbortHandle` Added bullet.
- `rs/moq-e2ee/CHANGELOG.md`: remove `abort(err)` from the Unreleased wrapper-shapes bullet.
- `rs/moq-audio/CHANGELOG.md`: update "aborts the track" under Unreleased to match drop-based stopping.
- `rs/moq-net/src/error.rs`: update `Error::Dropped`'s doc comment and user-visible `#[error(...)]` message (`"dropped without a finish or abort"` -> `"dropped without finishing"` or similar). At `:702`, `:765`, and `:981`, keep the explanation consistent with `Error::Dropped` still mapping to `StreamError::Internal` / `SessionError::Internal` on the wire (do not contradict the `Internal` mapping without a separate runtime decision).
- `rs/moq-ffi/src/error.rs:275-277`: update `MoqError::Dropped`'s doc comment (`"without finishing or aborting"`) and `#[error("dropped without a finish or abort")]`, which Go, Kotlin, Swift, and Python bindings display.
- `go/wrapper/errors.go`: update `ErrDropped` comment ("released without finishing or aborting").
- `rs/moq-ffi/src/test.rs`: update `demand_handle_outlives_finish` comment ("for a later `abort`").
- `doc/concept/moq-lite.md`: clarify that a dropped unfinished track relays as a lost route only after the broadcast closes; a plain drop while the broadcast stays open makes the relay re-ask the same source.
- Leave `rs/moq-net/src/model/group.rs:4066` untouched: group writers still have `abort`, so its "without a finish or abort" comment remains accurate.
- Check whether `c/moq/MIGRATE.md:30` was already cleared by [moq-dev/moq#10757](https://github.com/moq-dev/moq/pull/10757); only touch it if `#10757` has not landed yet and `sh/migrate.sh` permits it.

Public API: none (display message and doc/comment wording only). Wire: none.

## Closes

- [#10766](https://github.com/moq-dev/moq/issues/10766)
