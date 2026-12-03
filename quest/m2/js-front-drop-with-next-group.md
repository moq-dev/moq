# [M] A JS front's ordered reader reports a drop that lands with the group above it

## Goal

In `@moq/net`, an ordered reader of a logical track a front serves reports a run its serving copy gave up as a gap before the group above it, even when the drop and that group land before the next read, as a reader of the copy itself does (`gap from..4`, then `group 4`). Today the front hands out only `group 4`, already for a plain `drop` as well as `old` with and without a budget.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m2 beside the Rust counterpart, [front-drop-with-next-group](/quest/m2/front-drop-with-next-group.md) ([moq-dev/moq#10448](https://github.com/moq-dev/moq/pull/10448)), since the newest-first default makes this the common case on fronts (rejected: m3; waiting for rs2ts to replace js/net in m5).

Reproduction: the test in [moq-dev/moq#10458](https://github.com/moq-dev/moq/issues/10458), added to `js/net/src/resume.test.ts`, mirrors the Rust `a_fronts_ordered_reader_reports_a_drop_landing_with_the_group_above_it` and fails at its first case.

Where to start: `Subscriber.#tryResumed` calls `resume.tryDrop(delivered, 4n)` before handing out group 4, as the Rust `hand_out` calls `take_drops_below`, but `hooks.tryDrop(serving.sub)` returns nothing for the copy's run `0..4`, so nothing is queued. Follow how #10448 fixes the Rust side and keep the two in step.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10448](https://github.com/moq-dev/moq/pull/10448) (the Rust fix) merges, so the JS fix follows the approach that landed; check the PR state

## Closes

- [#10458](https://github.com/moq-dev/moq/issues/10458)

## Related

- [Rust counterpart](/quest/m2/front-drop-with-next-group.md) - same bug in `rs/moq-net`
