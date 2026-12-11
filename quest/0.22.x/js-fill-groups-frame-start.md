# [S] Start @moq/net flight fills at FillGroups.frameStart

## Goal

`@moq/net` exposes `FillGroups.frameStart(key: bigint): number` and `FillGroups.accept(key, info?)` starts a flight fill's group at `frameStart(key)`, mirroring Rust's `FillGroups::frame_start` and `FillGroups::accept`, retiring the internal `flightFrame`/`acceptFlight` hooks from [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990) (merged). Every in-repo fill handler writes the frames from the accepted frame on, never replaying a group from frame 0 into an offset producer.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10999](https://github.com/moq-dev/moq/issues/10999)):
- ✅ Plan in `0.22.x-later` waiting on [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990) as a public API (rejected: closing and keeping internal flight hooks; changing `FillGroups.start` to a `Position` in `0.23.0`).

Decided 2026-12-11 (maintainer, `/quest-run`):
- ✅ Change `FillGroups.accept(key, info?)` to start a flight fill's group at `frameStart(key)` now, mirroring Rust's `FillGroups::accept` (rejected: add `frameStart` plus an opt-in offset accept and switch the default in `phase = "breaking"`; add only `frameStart`). Chosen over the recommendation, which warned that handlers replaying a group from frame 0 would label frame 0 as the rejoin frame and deliver the wrong payload, so this PR fixes every in-repo handler instead of deferring the default.

Implementation guidance:
- Mirror Rust's `rs/moq-net/src/model/track/fill.rs` (`FillGroups::frame_start`, `FillGroups::accept`, and its `accept_from`):
  - Add `frameStart(key: bigint): number` to `FillGroups` in `js/net/src/fill.ts` returning the rider's starting frame for `key` (0 for keys after the start group).
  - Make `accept(key, info?)` start the flight group at `frameStart(key)`, rewrite its doc comment (which today tells handlers to write a group whole from frame 0) to say handlers write from `frameStart(key)`, then delete the `flightFrame`/`acceptFlight` hooks, keeping an internal flight predicate like Rust's `pub(crate) fn is_flight` (`frameStart` returns 0 for both ordinary fills and frame-zero flights, and `js/net/src/lite/subscriber.ts` routes on the difference), and move their callers (`js/net/src/lite/subscriber.ts`, `js/net/src/flights.test.ts`) to the public API.
- Find every in-repo fill handler that calls `accept` and writes a group's frames (as of 2026-12-11: `js/net/src/ietf/range.ts` and the archive responder in `js/net/src/fill.test.ts`, plus any other test or bench handler) and make each skip to `frameStart(key)` before writing, so a flight group's first written frame is the accepted frame.
- Tests: a fill handler opening a flight at a non-zero `frameStart(key)` receives and delivers exactly the frames from that index, subsequent groups start at 0, and each fixed handler's flight test asserts payload identity at a non-zero `frameStart(key)`, so it fails if that handler still replays from frame 0 (see it fail against the unfixed handler). The lite subscriber's `#fly` already asks upstream from the flight's frame and needs no skip.
- Note the behavior change for out-of-repo fill handlers ("`FillGroups.accept` now starts a flight's group at `frameStart(key)`; skip earlier frames before writing") in `js/net/MIGRATE.md`, the package's change log, under the next release section.

Public API: additive `FillGroups.frameStart(key: bigint): number`; behavior change to `FillGroups.accept` for flight fills. Wire: none.

## Closes

- [#10999](https://github.com/moq-dev/moq/issues/10999)
