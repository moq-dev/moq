# [S] Measure group preemption and bounded-SUBSCRIBE recovery cost before lite-08 takeover

## Goal

Measure on a lossless reader of more tracks than the stream cap (using the drop + bounded `SUBSCRIBE` baseline from [fetch-preempted-group](/quest/m3/fetch-preempted-group.md)): how often groups are preempted under congestion, and what drop + bounded `SUBSCRIBE` costs in RTT, bytes, and stall time compared to a paused-group continuation or stream takeover. Record the result to decide whether to build [group-takeover](/quest/m4/group-takeover.md) or delete it.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split the "Measure first" kill-switch out of [group-takeover](/quest/m4/group-takeover.md) into this standalone `[S]` quest requiring [fetch-preempted-group](/quest/m3/fetch-preempted-group.md), so measurement precedes the `[XL]` `lite-08` wire design.

Scope:
- Run the lossless multi-track stream-cap harness (`test/stream-credit` or simulator sweep) against `fetch-preempted-group`'s `lite-07` recovery (starting at the first missing frame via `Position` for uncompressed groups and frame 0 for DEFLATE groups).
- Measure preemption frequency, recovery latency, retransmitted bytes, and stall impact under realistic bufferbloat depths.
- If drop + bounded `SUBSCRIBE` is close enough that `lite-08` pause/takeover does not pay for its wire and multi-group-stream complexity, recommend deleting [group-takeover](/quest/m4/group-takeover.md).

Public API: none. Wire: none.

## Required

- [A reader fetches a group reset to make room](/quest/m3/fetch-preempted-group.md) - provides the `lite-07` drop + bounded `SUBSCRIBE` baseline this measures
