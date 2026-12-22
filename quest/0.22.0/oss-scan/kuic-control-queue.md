# [S] Drop queued kuic control frames once they are obsolete

## Goal

A stream ID queued for MAX_STREAM_DATA, STREAM_DATA_BLOCKED, or RESET_STREAM is always sendable, so checking for work is an emptiness test and draining is linear.

## Plan

From the 2026-12-15 security scan (ANT-2026-GKTP12TG, M10Y4P8C).

- `Retransmits::is_empty` (`connection/spaces.rs`) walks every queued ID to skip obsolete ones, on every `can_send`. Since [#11562](https://github.com/moq-dev/moq/pull/11562) a probe is a bare PING, so obsolete IDs stay queued while ACKs are withheld.
- `streams/state.rs` pops with `iter().next()` and `remove` on a hash set, which rescans emptied buckets each time.

Remove an ID from a queue once that queue's frame is obsolete, and pop from an ordered set. Finishing, resetting, stopping, or crediting a stream retires its MAX_STREAM_DATA or STREAM_DATA_BLOCKED, but a queued RESET_STREAM stays until it is sent or the stream is freed. Add a benchmark swept over queued streams. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-GKTP12TG.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-M10Y4P8C.
```
