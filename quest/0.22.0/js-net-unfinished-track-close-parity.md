# [M] Align @moq/net unfinished createTrack close and open-group readFrame with Rust Dropped

## Goal

Fix `@moq/net` so `readFrame()` on a held open group always settles when its `createTrack` track closes unfinished (unblocking `Json.Snapshot.Consumer.next()`), and align JS `createTrack` unfinished-close behavior and `Track.Producer.close()` docs with Rust `moq-net`'s terminal `Dropped` contract rather than continuing onto replacement tracks or reporting `Cancel`/`NotFound`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12521](https://github.com/moq-dev/moq/issues/12521)):

- ✅ Fix both the held-group `readFrame()` hang and align JS `createTrack` unfinished close with Rust `moq-net`'s terminal `Dropped` contract (rejected: hang-only fix preserving JS `Cancel` continuation onto replacement tracks; closing).

Context: in `js/net/src/track.ts:4642-4680`, calling `Track.Producer.close()` without `finish()` closes with `StreamCode.Cancel` (or `Unroutable`), leaving an open group's `readFrame()` unsettled forever (hanging `Json.Snapshot.Consumer.next()`), while track-level `nextGroup()` either continues onto a replacement `createTrack("x")` or rejects with `NotFound`. Rust `moq-net` settles both `held.read_frame()` and `reader.recv_group()` immediately with `Error::Dropped` regardless of replacement (`a_created_track_dropped_while_read_is_not_requested_again`).

Steps:

- Trace open-group teardown in `js/net/src/track.ts` and `js/net/src/group.ts`: when a `Track.Producer` closes unfinished, terminate every open group belonging to that track so pending and subsequent `group.readFrame()` calls settle with the terminal error instead of hanging.
- Align unfinished `createTrack` close in `js/net/src/broadcast.ts`, `js/net/src/track.ts`, and `js/net/src/resume.ts` with Rust `moq-net`'s terminal `Dropped` contract (never re-requesting or continuing onto a replacement `createTrack` with the same name), auditing callers and tests in `js/net` and `js/json` for any reliance on the old `Cancel` continuation.
- Update `Track.Producer.close()` TSDoc (and regenerate `js/net/api/index.api.md` if exports/docs change) so docs match the terminal unfinished-close contract.
- Add mocked-clock regression tests in `js/net` (with and without a replacement `createTrack`, covering both `held.readFrame()` and `reader.nextGroup()`) and in `js/json` (`Json.Snapshot.Consumer.next()` settling when `Json.Snapshot.Producer.close()` runs without `finish()`).

Public API: behavior alignment in `@moq/net` (unfinished `createTrack` close becomes terminal matching Rust `moq-net`; verify `just api-diff --deny --changed=origin/release js`). Wire: none.

## Closes

- [#12521](https://github.com/moq-dev/moq/issues/12521)
