---
title: Addressing by time
description: Seek to a group, publish a timeline, and keep group addresses valid across restarts.
---

# Addressing by time

A group takes its address from its first frame. On a video track with 1,000
ticks per second, a keyframe at 4 seconds starts group `4000`. If the next
keyframe starts group `6000`, you can seek to 4.5 seconds without knowing
either keyframe's address.

## Seek to a time

On moq-lite 07, put the target in a subscription range's **start**, in the
track's ticks. For example, to play from 4.5 seconds onward in JavaScript:

```ts
const reader = track.subscribe({
  ranges: [{ start: 4500n, order: "ascending" }],
})
```

In Rust, set the range's `start` to `track::Start::Time(4500)` and its
`order` to `track::Order::Ascending`. Leave `end` open to follow the track.
For a backward seek, open a fresh subscription so groups you've already
read can be delivered again.

Suppose group `4000` ends at `5500` and the next starts at `6000`.

| Request | Where playback can begin |
| --- | --- |
| Start at `4500` | Decode from the keyframe at `4000`. Suppress presentation until the target. |
| Start at `5500` or `5800` | Start at `6000`. The declared end is exclusive, so the pause belongs to neither group. |
| Start and end at `4500` | Read just group `4000`. A range's time end includes the group containing it. |

For the oldest available history, use `Start::Oldest` or omit `start` inside
the JavaScript range. For the live edge, call `subscribe()` without options.
History still depends on what the publisher retains. Each range has its own
priority and order, so you can give live video higher priority while reading
history oldest first. Order chooses among pending groups. Separate streams
can still arrive out of order.

## Read one exact group

When you know the start, use `track.fetch_group(4000, None).await` in
[Rust](/lib/rs/moq-net) or `await track.fetchGroup(4000n)` in
[JavaScript](/lib/js/net). Asking for group `4500` this way never returns
group `4000`, even when it contains that time.

On the wire, [moq-lite 07](/draft/moq-lite#positions) uses a bounded
`SUBSCRIBE` instead of `FETCH`. Its Position anchors pair a group start
with a frame index, so recovery can also resume at the first missing frame.

## Publish a timeline

Start each group at a point a new reader can decode independently. Group
starts must strictly increase along the track because relays cache by start
and readers discard duplicates. Two keyframes with the same start would
name the same group. Choose a timescale fine enough to distinguish them.
Frames within one group may share a timestamp, but time cannot go backward
and every frame must precede the next group's start. On an untimed track,
use increasing numbers instead of clock ticks.

How you end the group tells readers what they can reuse.

| Outcome | Publisher action | What a reader knows on moq-lite 07 |
| --- | --- | --- |
| Whole | Rust `finish_at(end)` or JavaScript `finishAt(end)` | `GROUP_END` followed by a clean stream finish proves the group is complete when read from frame zero. The end must be at least the last timestamp and at most the next start. |
| Incomplete | `finish()` | The stream finishes cleanly, but more frames may exist upstream. Keep the frames received without treating them as a whole group. |
| Aborted | `abort()` | The stream resets with an error. Another request may still recover the group. |

In the example, `GROUP_END` accounts for the span from `4000` up to `5500`.
The publisher declares the pause from `5500` up to `6000` with
`SUBSCRIBE_SKIP`. Group `6000` can arrive before an earlier group, so its
arrival alone cannot tell you whether anything starts in that interval.
A relay that cannot place a seek from its cache asks upstream and waits for
the answer.

## Restart a publisher

If the encoder restarts its clock, publish a **new broadcast identity** at
the same path. The default is a fresh identity with epoch zero. Readers
following the path get a new broadcast and can start decoding afresh.

Keep a stable identity only when the timeline continues. Persist the epoch
and announce a higher one on restart so relays prefer the new run over a
lingering route. Raising the epoch never frees old group addresses for reuse.
See [Identity and recovery](/concept/identity) for how to follow a restart.

## Interoperate with older peers

When sending these groups over moq-lite 01–06 or moq-transport, the Group IDs
are still `4000` and `6000`. Subtracting them measures neither lost groups
nor the number of groups to rewind.

- **moq-lite 01–02** carry no subscription start. Readers join live.
- **moq-lite 03–06** use the requested ID as a lower bound. Asking for
  `4500` starts at `6000`. Treat incoming sequence numbers as untimed keys,
  even on 05–06 where the sender can also supply frame timestamps.
- **moq-transport** also uses an ID lower bound for an absolute start.
  On a timed track, `ID_TIMESCALE` tells you how many ticks per second
  those IDs represent.

Upgrade relays together when moving from sequence numbers to timestamps.
Older releases that fill a hole with one `FETCH` per missing ID can turn
the jump from `4000` to `6000` into 1,999 needless requests. Current
moq-lite 05–06 connections avoid that scan.
