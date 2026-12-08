# [M] Frame-level resume for flights and route changes in @moq/net

## Goal

Recover streamed and `readFrame()`-joined chunked frames cut off mid-frame by a route switch or flight eviction in `@moq/net`'s `frame.Consumer` and `group.Consumer` by refetching the interrupted frame whole and skipping already-delivered bytes locally, matching Rust `frame::Consumer`'s `Resume` semantics without wire byte-offset messages or public JS API changes.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11112](https://github.com/moq-dev/moq/issues/11112) (deferred from [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990)). Placed in `0.22.x-later` as Wave 2 patch-safe Rust/JS parity.

Verified state:
- `js/net/src/group.ts:1296-1298, 1411-1415, 1471-1475, 1605-1607, 1927-1959` marks any mid-frame cut on a streamed or `#join()`-ed chunked frame as `#torn()`, permanently disabling `#recovers()` and `#resume()`, and `js/net/src/frame.ts:257-300` reads from a single `#frame` with no recovery state machine.
- Rust `rs/moq-net/src/model/frame.rs:1555-1576, 1668-1777` already settles the exact design (`enum Resume { None, Arriving, Route(Box<Routed>), Flight(Box<track::Refly>) }`, matching `quest/m3/unbounded-groups/README.md:26-33`): refetch the interrupted frame whole from a replacement route or flight, validate matching declared `size` and `inflated` (protocol violation on mismatch), and skip already-delivered bytes locally.

Implementation guidance:
- Port Rust's `frame::Consumer` `Resume` state machine into `js/net/src/frame.ts`, `group.ts`, and `resume.ts` for both streaming `readChunk()` and whole-frame `readFrame()` (`#join()`).
- Clear `#torn()` once mid-frame recovery handles interrupted chunked frames so subsequent frames in the group also continue cleanly on the replacement copy/flight.
- Add unit and interop tests covering mid-frame interruption during a route switch and during a flight eviction (including size/inflated mismatch error handling), and run `just test interop --all`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990) (`quest/m3/unbounded-groups/js-flights.md`) merges to `main`. Check with `gh pr view 10990 -R moq-dev/moq --json state` (`MERGED`).

## Closes

- [#11112](https://github.com/moq-dev/moq/issues/11112)
