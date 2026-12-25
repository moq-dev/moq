# [M] Serve held groups and report misses on moq-transport-22 widening fills

## Goal

Widening a bounded `moq-transport-22` or `moq-transport-23` subscription over history with aborted or evicted groups delivers every group the publisher still holds and reports missing groups via `END_OF_UNKNOWN_RANGE` and `track::Producer::drop_received` (and non-existent groups via `END_OF_NON_EXISTENT_RANGE` and `skip_received`) so readers can recover them instead of stalling.

Boundaries and non-goals: scope this to subscription fills only (standalone range `FETCH` sharing `RangeSource::new` keeps refusing ranges with missing groups when no range source can fill them); keep `phase = "additive"` (`just api-diff --deny` passes) and add no new wire format.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13748](https://github.com/moq-dev/moq/issues/13748).

Sequence after [PR #13742](https://github.com/moq-dev/moq/pull/13742) (currently open for `quest/0/transport-22-bounded-subscribe-stall.md`), which edits the same `rs/moq-net/src/ietf/publisher.rs` and `rs/moq-net/tests/integration/subscribe_ranges.rs` paths; milestone `0` already sorts ahead of `0.22.0`.

### Code context

- **Publisher (`rs/moq-net/src/ietf/publisher.rs`)**:
  - `RunFill` (`:3187`) constructs `RangeSource::new(&self.track, start.group..last, priority, flate)?`.
  - `RangeSource::new` (`:910`) checks whether the cache holds every group in `groups` (allowing only proven skips via `track.skipped_below`). When a group is aborted or evicted and `!track.has_range_source()`, `:937` returns `Err(Error::Stream(StreamError::NotSupported))`, resetting the entire fill stream even though the publisher holds other groups in the range and already advanced the live cursor past the fill.
  - `FetchRangeWrite::mark` (`:5953`) already emits `ietf::FetchObject::EndOfRange` with `END_OF_NON_EXISTENT_RANGE` for skipped runs and `END_OF_UNKNOWN_RANGE` for unskipped gaps.
  - Standalone range `FETCH` also calls `RangeSource::new` at `Fetch::found` (`:312`) and must keep refusing incomplete ranges when `!track.has_range_source()`.
  - Also check `FindLast::new` (`:3162`, `:790-885`) when missing groups sit at the high end of a widening fill so the publisher serves the held groups below and marks trailing misses (or reports the full missing range cleanly) instead of resetting the whole fill.
- **Subscriber (`rs/moq-net/src/ietf/subscriber.rs`)**:
  - `RunFill::poll_objects` (`:7390`) currently rejects `Some(Fetched::Range { .. })` with `Error::Stream(StreamError::NotSupported)`, which fails fills carrying `END_OF_UNKNOWN_RANGE` or `END_OF_NON_EXISTENT_RANGE` (including mid-fill evictions the publisher already marks).
  - `RecvFill` (`:7238-7243`) on fill error sets only `Fill::failed(largest)` (`Fill::failed` at `:375`), which only covers the largest group's head; other groups in a failed or partially marked widening fill are never reported missing to the track model.
  - `track::Producer::drop_received` (`rs/moq-net/src/model/track/producer.rs:1102`) records upstream drops for a subscription (mirrored by `moq-lite` at `rs/moq-net/src/lite/subscriber.rs:7663`, alongside `skip_received` at `producer.rs:1095` / `lite/subscriber.rs:7693`).
- **JS (`js/net/src/ietf/`)**:
  - `js/net/src/ietf/subscriber.ts:2389` rejects `object.kind === "endOfRange"` with `JoinUnsupported` inside the fill handler, whereas `js/net/src/ietf/range.ts:143-165` already decodes draft-22 and draft-23 `endOfRange` group/object deltas and distinguishes `EndOfRange.NonExistent` from unknown gaps.
  - `js/net/src/ietf/publisher.ts:1852` (`#runFill`) currently serves only `fill.kind === "group"` (single-group fills) and throws `"fill is not supported"` for multi-group fills.

### Approach

1. **Publisher fills only (`rs/moq-net/src/ietf/publisher.rs`)**:
   - Allow `RangeSource::new` (via an explicit parameter or fill-only constructor, leaving `Fetch::found` at `:312` strict) to return `RangeSource::Cached` for subscription fills even when some groups in `start.group..last` are missing and `!track.has_range_source()`, so `FetchRangeWrite` streams every held group and calls `mark` (`:5953`) to emit `END_OF_UNKNOWN_RANGE` for evicted/aborted gaps (and `END_OF_NON_EXISTENT_RANGE` for proven skips).
   - Check the boundary where the high end of the widening fill is itself missing so held lower groups are still delivered and trailing missing groups are marked rather than lost to a reset.
2. **Subscriber fill handling (`rs/moq-net/src/ietf/subscriber.rs`)**:
   - Accept `Fetched::Range` markers in `RunFill::poll_objects` (`:7390`), decoding draft-22 absolute vs draft-23 delta Group/Object IDs (mirroring standalone range fetch validation and `js/net/src/ietf/range.ts:143-165`) and keeping `EndOfGroup` / `prior_group` tracking accurate.
   - Report `END_OF_UNKNOWN_RANGE` spans (and any uncovered groups of a failed widening fill) to `track::Producer::drop_received` (`producer.rs:1102`, matching `lite/subscriber.rs:7663`), and report `END_OF_NON_EXISTENT_RANGE` spans to `track::Producer::skip_received`, while keeping `Fill::failed(largest)` for a missing live-tail head.
   - Older subscribers that still refuse `EndOfRange` in a fill reset the fill stream, matching today's behavior without any wire break.
3. **JS parity check (`js/net/src/ietf/`)**:
   - Inspect `js/net/src/ietf/subscriber.ts:2389`, `js/net/src/ietf/range.ts:143-165`, and `js/net/src/ietf/publisher.ts` (`#runFill`). Update JS fill decoding (and JS publisher fills if multi-group fills are served or exercised over interop) so Rust and JS interoperate cleanly on `END_OF_UNKNOWN_RANGE` / `END_OF_NON_EXISTENT_RANGE` in fills per Cross-Package Sync.
4. **Verification**:
   - Add deterministic regression tests in `rs/moq-net/tests/integration/subscribe_ranges.rs` reproducing `#13748`: publish groups 0..=4 with group 1 aborted (and a second case with group 1 evicted), subscribe to 3..=4, read both, widen to 0..=4, and assert groups 2 and 0 are delivered on `moq-transport-18`, `moq-transport-22`, and `moq-transport-23`, both direct and through a relay. Also verify standalone range `FETCH` still refuses incomplete ranges when no range source exists.
   - Run `just check`, `just api-diff --deny`, and `just test interop --all`.

Public API: none. Wire: none (reuses existing `END_OF_UNKNOWN_RANGE` / `END_OF_NON_EXISTENT_RANGE` markers).

## Closes

- [#13748](https://github.com/moq-dev/moq/issues/13748)

## Related

- [A moq-transport group head is a flight](/quest/0.24/ietf-fill-refill.md) - redesigns the `Fill` handoff in the same `rs/moq-net/src/ietf/subscriber.rs` paths
- [An Absolute join never races an older-history FETCH](/quest/0.24/ietf-absolute-join-race.md) - related draft-22 fill and range `FETCH` interaction in `rs/moq-net/src/ietf/subscriber.rs`
- [PR #13742](https://github.com/moq-dev/moq/pull/13742) - currently open; fixes bounded `moq-transport` range replacement in `publisher.rs` and `subscribe_ranges.rs`
