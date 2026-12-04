# [S] An arrival reader of a finished track returns a group created below its end as it lands

## Goal

`Subscriber::recv_group` on a publisher's own track that already finished returns a group created below the end as soon as it lands, as a relay's arrival reader does. Today it holds the group back until the keys still owed below it settle.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3 (rejected: close, since only timing differs, not which groups are read).

Shortest history (writer handle held, so key 1 stays owed): `[Create(2), Finish] | [Create(0)]`. Read directly, the arrival reader yields `group 2` and then waits. Through one or two relay hops it yields `group 0`, `group 2`, and then waits. Adding `Release` after `Create(0)` makes every path read `group 0, group 2, end`.

Reproduce: in the cache-parity model (`rs/moq-net/tests/integration/publisher_accounting.rs`, `parity` module, from [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)), remove the exclusion that disables `Create` after `Finish` in `History::step` and run `cold_copies_read_as_the_source`. The fix lifts that exclusion for good.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446) merges, adding the parity model this quest reproduces with; check the PR state

## Closes

- [#10455](https://github.com/moq-dev/moq/issues/10455)

## Related

- [Cache-gap soundness](/quest/m2/lite07-wire-invariants/cache-gap-soundness.md) - adds the parity model this reuses
