# [M] A JS plain reader of a received copy reads what Rust's does

## Goal

In `@moq/net`, a plain ordered reader of a received copy (`copy.subscribe(budget).ordered()` on a copy from `hooks.receiveTrack`) reads the same sequence as the Rust plain reader in every case of `a_fronts_ordered_reader_reports_a_drop_landing_with_the_group_above_it` (`rs/moq-net/src/model/resume.rs`): `gap from..4`, then `group 4`, after `group 0` when the copy holds it. Non-goals: changing the Rust reader.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3 (rejected: close and wait for [rs2ts-js](/quest/m5/rs2ts-js.md), as for the sibling [js-front-drop-with-next-group](/quest/m2/js-front-drop-with-next-group.md)).

The divergence table is in [#10497](https://github.com/moq-dev/moq/issues/10497). There are two separate gaps:
- **Time start placement on a received copy.** Rust places a time start at the group below it as soon as the copy holds that group. JS waits for a group above, and never places it when nothing is below.
- **A received stale verdict under a history reader.** Both languages leave `settles` false for `staleHole(1h)`, because a time start's budget is unbounded (`js/net/src/internal.ts`, `rs/moq-net/src/model/track.rs`). Rust still reports the gap, since the copy received it as its upstream's verdict. JS passes over it from 0, and holds group 4 back from 1.

To reproduce, take "a front's ordered read reports a drop landing with the group above it" in `js/net/src/resume.test.ts` (added by [moq-dev/moq#10496](https://github.com/moq-dev/moq/pull/10496)) and assert the Rust sequence for every case. That PR asserts it only where JS already agrees. Fix each gap at its root, and make the test assert the Rust sequence for every case.

Public API: none. Wire: none.

## Required

- [A JS front's ordered reader reports a drop that lands with the group above it](/quest/m2/js-front-drop-with-next-group.md) - lands the shared test this quest widens

## Closes

- [#10497](https://github.com/moq-dev/moq/issues/10497)

## Related

- [A JS reader drains a burst of drop runs in one pass](/quest/m3/js-drop-drain-linear.md) - touches the same drop queue
