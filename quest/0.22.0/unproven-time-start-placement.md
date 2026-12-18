# [M] Never place an unresolved time start from a reader's own give-up, refusal, or drop

## Goal

Both `moq-net` and `@moq/net` keep an unresolved time start waiting while an unread held group below it may contain it, never placing it from the reader's own give-up, refusal, or drop, until a skip, finished group span, or upstream start answer proves the boundary.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12272](https://github.com/moq-dev/moq/issues/12272). Per `AGENTS.md`, caching and local timeline resolution may place a `Time` anchor locally only when held state proves the boundary (a finished group's `GROUP_END` span, `SUBSCRIBE_SKIP`, or an upstream `SUBSCRIBE_START`); otherwise the reader must wait.

Current state:
- [moq-dev/moq#12215](https://github.com/moq-dev/moq/pull/12215) (`6bb2a33db2`, merged to `main`) already fixed the JS stale case in `#waitTimeStart` (`js/net/src/track.ts:8790-8829`, adding `#heldMayContain`).
- Remaining open cases to finish together in one PR (per `AGENTS.md` Cross-Package Sync):
  1. **JS (`js/net/src/track.ts`)**: `Hole::Drop` still places an unresolved time start at group 0 through a separate path even when no skip, finished group span, or upstream start answer proved the boundary.
  2. **Rust (`rs/moq-net/src/model/track/cursor.rs`)**: `Cursor::poll_time_start` (`cursor.rs:2639`) still treats every key from `floor..=time` as "accounted for" using the reader's own misses, unfillable refusals, and track drops (`Hole::stale` and `Hole::Drop`), placing the time start past an unread held group below it (e.g., held group 0, request `ranges: [{ start: 1 }]` with no upstream answer, give up `1..4` via stale or drop, write group 4).

Guidance:

1. Update Rust `Cursor::poll_time_start` (and any companion drop placement path) and JS's `Hole::Drop` placement path in `js/net/src/track.ts` so both languages keep an unresolved time start waiting whenever an unread held group below it may contain it, until a skip, finished group's span, or upstream start answer proves the boundary.
2. Add the no-answer cases of `a_fronts_ordered_reader_reports_a_drop_landing_with_the_group_above_it` (and the stale case in Rust) in both Rust and JS asserting the read waits until upstream answers.
3. Check the `verify-subscribe` and `verify-resume` TLA+ skills' Coverage tables for touched files and run them if covered; run `just test interop --all` if wire behavior is touched.

Public API: none. Wire: none.

## Related

- [Unproven starts on lite-07](/quest/0.22.0/lite07-unproven-starts.md) - related timeline start boundary enforcement

## Closes

- [#12272](https://github.com/moq-dev/moq/issues/12272)
