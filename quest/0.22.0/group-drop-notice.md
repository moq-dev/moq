# [M] A group producer abandoned without abort() tells its track at once

## Goal

When an unfinished `group::Producer` is dropped, or aborts itself on an oversized write (`abort_too_large`) or a conflicting frame (`abort_conflict`), its track learns of the loss at once, as it does for `Producer::abort()` (`TrackState::abandon_group`). Then a lite-07 subscription that owes the group unread names it in `SUBSCRIBE_DROP` without waiting for the track's next change, and every asked start settles even on a quiet track.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3 (rejected: close, since only a track that stays quiet stalls).

Found by the range-accounting model (`rs/moq-net/src/lite/publisher/accounting_model.rs`). `a_dropped_group_owed_unread_waits_for_the_next_change` pins it: with `[Open, Write, Drop]`, start 0 is never delivered or named once quiet, while `[Open, Write, Drop, Write]` names `SUBSCRIBE_DROP [0..1]`.

Why it isn't a one-line fix: `Drop for group::Producer` can't call `abandon_group` the way `abort()` does. Unfinished producers are dropped while the track lock is held (e.g. `insert_flight` when `group.bound(frames)?` fails), and kio locks have no try-lock, so an eager notice can deadlock. Options to weigh: a lock-free abandonment notice (a flag the track's readers poll, or a deferred reclaim queue), or stop dropping producers under the track lock. Prefer the one that deletes more special cases. The two group-lock abort paths named in the Goal should share the fix ([review note](https://github.com/moq-dev/moq/issues/10459)).

When fixed, add `Op::Drop` back to `Accounting::events` and delete the pinned test.

Public API: none. Wire: none.

## Closes

- [#10459](https://github.com/moq-dev/moq/issues/10459)
