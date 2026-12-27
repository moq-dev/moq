---
title: Addressing by time
description: Seek to a time, fetch a single group, and publish a clean timeline
---

# Addressing by time

On a timed track, each group's address is its first frame's timestamp. On a video track at 1,000 ticks per second, a keyframe at 4 seconds starts group `4000`, and the next keyframe at 6 seconds starts group `6000`. Because addresses are timestamps, you can seek to 4.5 seconds without knowing where keyframes landed.

## Seek to a time

On `moq-lite-07` (the default; [older versions](#older-protocol-versions) differ), pass the target time (in the track's ticks) as a range's `start`. For example, to play from 4.5 seconds onward in TypeScript:

```ts
const reader = track.subscribe({
  ranges: [{ start: 4500n, order: "ascending" }],
})
```

In Rust, set `start: track::Start::Time(4500)` and `order: track::Order::Ascending`. Leave `end` open to keep following live. For a backward seek, open a new subscription so already-read groups can be delivered again. The publisher must keep them: set the track's `max_age` (Rust) or `maxAge` (JS), which by default retains nothing behind the newest group.

Suppose group `4000` ends at `5500` and the next starts at `6000`:

| Request | Result |
| --- | --- |
| Start at `4500` | Starts at group `4000` (decode from its keyframe, present from `4500`). |
| Start at `5500` or `5800` | Starts at group `6000` (declared end is exclusive, so the pause belongs to neither group). |
| Start `4500`, end `4500` | Reads only group `4000`. |

To read from the oldest retained history, use `Start::Oldest` (Rust) or omit `start` inside the range (JS). Calling `subscribe()` with no options joins at the live edge.

## Read one exact group

When you know the exact group start, fetch it directly: `track.fetch_group(4000, None).await` in [Rust](/lib/rs/moq-net) or `await track.fetchGroup(4000n)` in [TypeScript](/lib/js/net). Exact fetches require the group's exact start timestamp (`4500` will not match `4000`).

To read only the start of a group, such as a video group's keyframe, limit the fetch to its first frames: `group::Fetch::default().with_frame_limit(NonZeroU64::new(1))` in Rust or `track.fetchGroup(4000n, { frameLimit: 1 })` in TypeScript. Relays and archives send only those frames of it; a peer older than `moq-lite-07` sends the whole group.

## Publish a timeline

- Start each group at an independent decode point (a keyframe or full snapshot).
- Group starts must strictly increase along a track. Pick a timescale fine enough that two groups never share a start.
- Timestamps within a group cannot go backward and must stay below the next group's start. On untimed tracks, use strictly increasing integer keys instead.
- Close completed groups with `finish_at(end)` (Rust) or `finishAt(end)` (JS) as soon as you know the exclusive end time, or hold the group until the next append and pass its start, so relays can answer seeks across pauses from cache. The deprecated plain `finish()` closes cleanly without declaring an end span; dropping the writer (Rust) or `abort()` (elsewhere) resets the group stream.

If an encoder restarts its clock, publish under a new [publisher identity](/concept/identity) at the same path instead of reusing old timestamps.

## Older protocol versions

Over `moq-lite` 03–06 and `moq-transport`, group IDs are still sparse timestamps (do not subtract them to count groups), and a requested start acts as a lower bound (asking for `4500` starts at `6000` instead of `4000`). `moq-lite` 01–02 always join live.
