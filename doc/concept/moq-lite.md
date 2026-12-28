---
title: moq-lite
description: "The generic live pub/sub layer: broadcasts, tracks, groups, frames, and congestion control"
---

# moq-lite

`moq-lite` is the live pub/sub protocol at the core of MoQ. It is a small, forward-compatible subset of IETF [moq-transport](/concept/standard), simple enough to implement in an afternoon while interoperating with third-party relays such as [Cloudflare](https://moq.dev/blog/first-cdn). The wire spec is [draft-lcurley-moq-lite at `moq-lite-07`](https://github.com/moq-dev/moq/blob/6ce04716a703e889eed4f9142a25de6e37ca6b59/drafts/draft-lcurley-moq-lite.md); the [working draft](/draft/moq-lite) describes `moq-lite-08`, which nothing negotiates yet.

Clients negotiate `moq-lite-07` by default and fall back to older versions or `moq-transport` (drafts 18–22) automatically.

## Terminology

| Term | Meaning | IETF moq-transport name |
| --- | --- | --- |
| **Session** | One bidirectional connection (publish and subscribe simultaneously). | Session |
| **Origin** | Local routing table of broadcasts visible to a session, scoped by URL path. | (none) |
| **Broadcast** | Named, discoverable collection of tracks from one publisher. | Namespace |
| **Track** | Live sequence of groups (or unreliable datagrams). | Track |
| **Group** | Ordered, reliable sequence of frames delivered on its own QUIC stream. | Group |
| **Frame** | A sized chunk of bytes. | Object |
| **Datagram** | One small unreliable payload on a datagram track. | Datagram |

Broadcasts are named by `/`-separated segments (for example `room/alice`). Empty segments (leading, trailing, or doubled `/`) are invalid.

## Discovery

A session watches announcements under a path prefix. The peer sends what is currently live, signals **synced** (so a player can immediately distinguish "offline" from "still loading"), and then streams additions and removals as they happen. That powers room rosters, player online/offline state, and [relay clustering](/bin/relay/cluster) without polling.

An announcement is a **route** covering a path prefix:

- Publishers normally announce each broadcast's exact path so subscribers can enumerate them.
- On-demand services (such as a transcoder pool) announce a short prefix and start broadcasts only when a subscriber requests a path beneath it. See [work on demand](/concept/identity#work-on-demand).

A broadcast has no "finished" state: online means announced, offline means withdrawn. Content ends when the publisher finishes its tracks (and for media, its catalog). Keeping a finished broadcast announced for late readers (such as `--linger` in [`moq import`](/bin/cli)) is an application policy.

### Publisher identities

Every route carries a **publisher identity** naming one continuous stream timeline at a path, plus an **epoch** counter within that identity.

- **Same identity resumes**: when a stream is carried across multiple routes or CDNs, subscriptions fail over mid-group without interruption.
- **New identity restarts**: when an encoder restarts (resetting its timestamps), it gets a fresh identity. Followers switch to the new stream cleanly instead of stalling on old timestamps, and relays drop the old stream's cache.

See [Identity and recovery](/concept/identity) for the full contract.

### Multiple CDNs

An application can connect to multiple relays or CDNs at once under one origin and rank them with a per-link priority (`with_priority` in Rust, `withPriority` in JS; higher wins, default `0`). Traffic prefers the highest-priority healthy route and fails over seamlessly when routes share a publisher identity (`moq-lite-07`).

### Hidden broadcasts

Any path segment starting with `.` (such as `.stats/node`) is hidden from normal discovery listings, like a Unix dotfile. Subscribers can still subscribe by exact name or opt in to listing hidden paths.

## Grants and listings

Authorization grants and discovery listings are sets of **path prefixes**. A prefix matches itself and everything beneath it on segment boundaries (`room` covers `room` and `room/alice`, not `roomy`; the empty prefix `""` covers everything). Wildcards like `*` or `**` are not used in grants or listings.

A subscriber connected to a URL path sees broadcast paths relative to that root.

## Authorization

Every connection carries an initial credential (in `SETUP`, `?jwt=`, or mTLS). On `moq-lite-07`, a session can also present additional tokens **in band** over an Auth stream to renew expiring credentials or add permissions without reconnecting, and reads back the exact publish/subscribe grant the relay approved.

Losing access to a path resets only the affected subscriptions. A broadcast published outside the session's grant is withheld and logged while the session stays up, and announced if a later grant covers it. See [Authentication](/bin/relay/auth).

## Subscriptions

Subscribers pull. Nothing is transmitted until someone subscribes, and relays merge duplicate subscriptions upstream.

Each subscription specifies one or more **ranges** (live join, time range, or oldest available history) with per-range congestion knobs:

| Knob | Effect |
| --- | --- |
| **Priority** (`-128..127`, default `0`) | Higher priority gets bandwidth first. Put audio above video, and base layers above enhancements. |
| **Order** | Send newest groups first for live playback (default), or oldest first for catch-up and recording. |
| **Ranges** | Which groups to request: live join (default), a time/key range, or oldest history. See [Addressing by time](/concept/time-addressing). |
| **Max** (live joins) | How far behind the live edge a group is still worth waiting for, which also decides how far back the join starts. A reader skips only to avoid blocking, never past data it already has. `0` (default) starts at the live edge and never waits behind a newer group; `None`/`null` defers to the publisher's max age. |

For example, a video call might subscribe to:

| Track | Priority | Order | Live join max |
| --- | --- | --- | --- |
| audio | 100 | ascending | 500 ms |
| video | 50 | descending | 2 s |

Under light congestion, video skips stale frames; under heavy congestion, video pauses while audio keeps flowing within 500 ms.

A few other subscription behaviors to know:

- **Publisher max age**: publishers set how long superseded groups stay fresh (`max_age`). Authored tracks default to `0` (live edge only); media tracks default to 30 seconds so late joiners and [HLS](/bin/hls) can fetch recent segments. The newest group never expires while the track is live.
- **Timed vs untimed tracks**: a track either declares a timescale (every frame carries a timestamp; groups are keyed by their first frame's timestamp) or is untimed (groups are keyed by rising numbers).
- **Metadata subscriptions**: `broadcast.meta(name)` delivers group/frame headers (timestamps and sizes) without payloads, useful for monitoring or standby failover without paying for media bytes.
- **Compressed tracks**: publishers can enable per-group DEFLATE compression on repetitive tracks like JSON; relays forward compressed bytes or inflate once for older peers. See [Compressed tracks](/concept/compression).

### Refresh

A publisher can opt a track into **refresh** so subscribers can request a fresh group (a new keyframe or full JSON snapshot) on demand:

- **Byte ratio**: a newly joining subscriber automatically asks for a fresh group if the current group's deltas exceed `ratio` times its first frame.
- **Interval**: rate-limits how often refreshes trigger, coalescing concurrent viewer requests through relays.
- **Explicit request**: a subscriber calls `refresh()` on its track consumer; the publisher watches `demand().refresh` and opens a new group.

## Datagrams

A track is either a **stream track** (groups of frames) or a **datagram track** (small, unreliable, unordered datagrams under ~1200 bytes, never retransmitted or cached). Datagrams suit real-time sensor data or ultra-low-latency audio where loss is better than delay.

Datagram tracks have their own namespace separate from stream tracks and support live priority only (no history or fetch).

They also work over the WebSocket and TCP fallbacks (QMux, `qmux-01` or newer), with a trade-off: a congested sender still drops queued datagrams, but TCP retransmits anything already sent, so one lost packet delays everything behind it. Prefer QUIC or WebTransport when latency matters.

## What moq-lite leaves out

Compared with full IETF `moq-transport`, `moq-lite` omits server push, multi-group fetches, subgroups (use a track per layer instead), object gaps, per-object metadata, and pause/resume (unsubscribe instead). See [Standards](/concept/standard) for interop details.
