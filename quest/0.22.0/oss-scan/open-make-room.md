# [M] Find the lowest-priority stream without sorting them all

## Goal

A pending stream open costs a few lookups, however many streams are open or waiting, and preempts exactly the streams it does today.

## Plan

From the 2026-12-15 security scan (ANT-2026-N2Y1SXGK).

`make_room` (`rs/moq-net/src/transport/open.rs`) upgrades, locks, and sorts every listed stream on each pending poll, for every waiter. Keep the listing ordered by rank, moving an entry when its group takes a turn or its priority changes, and don't walk the waiters: only the first one not yet owed a reset can take the lowest stream, but a later one may still reset an older stream of its own group, so index waiters whose group has a stream open. Extend the queue's kla check. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-N2Y1SXGK.
```
