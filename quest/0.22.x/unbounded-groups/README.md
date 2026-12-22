# [S] Unbounded groups

## Goal

Groups have no fixed size cap. `MAX_GROUP_FRAMES` is already gone
([moq-dev/moq#6993](https://github.com/moq-dev/moq/pull/6993)), and
`MAX_CACHE_BYTES` (32 MB) stops capping groups and instead bounds how much of
a group's live tail is held. A group sheds whole frames from its front once
its tail passes 32 MB, or sooner when the shared cache pool is over budget,
so one long group never grows without bound even on a relay with no cache
capacity set. A reader or FETCH that reaches a shed front is served by a
flight, a separate paced copy filled from upstream or the publisher's own
refill handler; failing that, it asks for a new group (refresh), and otherwise
it gets `Evicted`. Readers never fail just because a group got big. The
motivating workloads are long-lived single groups (data/log tracks, audio,
window timelines) and video with very long GOPs.

The hot write and read path for ordinary groups does not regress.

Non-goals: pinning memory for slow readers, byte-precise refill over
moq-transport, starting a reader mid-group at whatever the cache still
holds (a tail join), and frames over 32 MiB in Rust or mid-frame resume.

## Plan

Decided 2026-11-15 (maintainer, on
[moq-dev/moq#8837](https://github.com/moq-dev/moq/pull/8837)): ✅ delete Byte
holes (rejected: keep it parked). No consumer sends frames over 32 MiB, so a
Rust frame stays capped at `MAX_CACHE_BYTES` and mid-frame resume is out until
one does. JS byte holes, which only mirrored it for `@moq/net`, went with it. A frame cut off partway on a route failure is
refetched whole and the reader skips what it read (`frame::Consumer`'s
`Recover`). The decisions below on byte positions, segment shedding, and the
byte offset on the lite wip are history until then.

Decided 2026-11-05 (maintainer, /quest-plan), on the open questions of
[moq-dev/moq#7944](https://github.com/moq-dev/moq/pull/7944), which landed
flights:

- A compressed group's flight starts at frame 0, since every later frame
  builds on the ones before it, and its riders skip ahead to their frame. The
  prefix is transferred once per flight. Carrying the inflater's state from the
  cached copy, and keeping refresh or `Evicted` for compressed groups, were
  rejected.
- Paced batch fills were their own quest, landed in
  [moq-dev/moq#8017](https://github.com/moq-dev/moq/pull/8017): `Fill::wanted_changed`
  yields the next group only once a reader picked up the one before.
- No cap on concurrent flights per group: memory is bounded by each flight's
  tail and pool debt, and the cost of more flights is upstream transfer.
  Revisit with relay evidence.
- A moq-transport FETCH is answered from metadata: FETCH_OK follows once the
  publisher learns the group's live edge, and its objects stream after it,
  riding flights, with no whole-group buffer. A FETCH of a live group is
  refused unless its range ends below the live edge, and a failure after
  FETCH_OK resets the stream. FETCH stays single-group. (The live-group refusal
  was partially superseded 2026-12-04 by [ietf-live-fetch-cap](https://github.com/moq-dev/moq/pull/10816),
  which caps implicit-Largest filters on open live groups at Largest Object on
  origin and moq-lite-relayed tracks while keeping explicit whole-group and
  past-edge live FETCHes refused on all drafts.)

Decided 2026-10-28 (maintainer, after an audit of the plan and
[moq-dev/moq#6993](https://github.com/moq-dev/moq/pull/6993)):

- A group sheds its front once its live tail passes 32 MB
  (`MAX_CACHE_BYTES`), not only under pool debt. The relay's default pool has
  no byte capacity and the latest group is exempt from idle expiry, so
  shedding on pool debt alone let one live group grow without bound once the
  group caps went. The 32 MB counts a group copy's live tail (its
  `kio::log` run), and nothing is kept below it: no head, no refilled runs.
  (Superseded 2026-12-06 by [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988),
  which adds an evictable ~1 MiB warm-start `Head` on reflyable uncompressed
  `offset == 0` `latest_group` copies, ordered Tier 1b refresh-eligible before
  Tier 1a non-refreshing with superseded still-open groups moving to Tier 4, and
  allows replacing `kio::log` if a unified store benchmarks as fast.)
- With [fastest-reader pacing](https://github.com/moq-dev/moq/pull/7664),
  the 32 MB is one budget split between "ahead" (bytes the fastest reader has
  not read, bounded by pacing) and "behind" (bytes it has read, kept for
  slower readers). Shedding never passes the fastest reader, and the ahead
  window is at most 16 MB, so a reader within the behind half of the
  fastest one keeps up and a slower one falls off.
- A reader at a shed frame, a late joiner or one that fell off, is served by
  a flight ([moq-dev/moq#7944](https://github.com/moq-dev/moq/pull/7944)) when the publisher has a
  refill handler: a separate copy with its own upstream fill and 32 MB tail,
  paced by its fastest rider. A reader joins a flight only within 16 MB of
  its fastest rider, and hands over to the copy ahead at the same frame once
  it gets within 16 MB of that copy's fastest rider. (Fixed 16 MB `ADMIT`
  superseded 2026-12-06 by dynamic `ADMIT` bounded by actual retained bytes in
  [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988).) Without a handler it
  asks for a new group on tracks that opt into refresh, else gets `Evicted`.
  This replaces in-place refill into runs below the log, and reopens
  2026-10-24's rejection of paced trains.
- No tail join, opt-in or otherwise: a reader never starts at an arbitrary
  offset inside a group. Joiners resync at a group boundary, by a flight, or
  by refresh, where the publisher starts a new group with a fresh snapshot
  or keyframe (delta compression), as HLS joiners start at a segment.
  Keeping a group's head for joiners (middle eviction) was dropped for the
  same reason. (Reopened 2026-12-06 for the evictable ~1 MiB warm-start `Head`
  prefix in [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988); tail
  joins remain out of scope.)
- Compressed groups are not special: they shed under the same rules as
  plain groups, with no separate budget or carve-out.
- Prior art splits the same way: Varnish streaming, ATS read-while-writer,
  and WHATWG `tee()` fan out at the writer's pace and buffer everything;
  Varnish `transit_buffer` and nginx unbuffered proxying pace one client;
  HLS and DASH cut a stream into finite segments joiners start at. This epic
  is `tee()` with a bounded buffer, paced on the fastest branch.

Moved to m3 2026-11-12 (maintainer, /quest-audit): front eviction and flights already removed the record ceiling for a long-lived log, which is why it held the cut since 2026-10-23, and the children left are additive.
Making `Stream` roll groups instead was rejected (2026-10-23):
its readers reject a second group (`Rolled`), and a `Window` that never pops
is already the rolling log. Pointing `Stream`'s docs at `Window` in the
meantime was declined.

Decided 2026-10-24 (maintainer interview): one group should work as an
indefinite stream, since many applications are 1:1 and keeping a whole
group just in case someone joins is wasteful. (Its unpaced exact-hole
refills, and its rejection of reader-paced trains that merge, were
superseded 2026-10-28 by flights.) When nothing serves a hole, the reader
gets `Evicted` and a joiner falls back to `Info::refresh`. The live
edge is paced by its fastest reader (decided 2026-10-25, superseding
2026-10-24's "never paced by readers"; see
[Fastest-reader pacing](https://github.com/moq-dev/moq/pull/7664)), so a
byte stream over MoQ loses nothing to a reader that keeps up. Groups are bounded by bytes, with each
frame's slot charged to the pool and the 32 MB tail. Front eviction landed
in [moq-dev/moq#6993](https://github.com/moq-dev/moq/pull/6993)
(`GroupState::trim` and `shed` in `rs/moq-net/src/model/group.rs`).

Decided 2026-10-16 (maintainer interview):

- #3585 replaced front eviction with a `GroupTooLarge` abort because a reader
  that kept up streamed the whole group while a late one got `Lagged`. A
  flight removes that inconsistency where the publisher allows replay, and
  refresh resyncs a late reader where it doesn't.
- Prior art (nginx slice, Varnish, ATS, Squid, Fastly/Akamai segmented
  caching, Chromium sparse entries, pingora-cache) splits two ways:
  - Append-and-follow storage (Varnish, ATS, Pingora) streams an object
    whose length is unknown, but evicts it only whole.
  - Fixed slices (nginx slice, Fastly) evict independently, but need a known
    total length.

- Holes and flight starts are addressed by `(frame, byte)` positions, not
  group-wide byte offsets. Small frames never use the byte. Route
  failover's `Recover` continues a half-read frame at its byte, but it
  refetches the frame from its start and skips locally, so a byte-precise
  request is new work.
- Large frames become chains of sealed segments. Small frames keep a single
  `Bytes`.
- QUIC receive credit is released per segment, so an arbitrary-size frame
  never needs a matching receive allowance. The aim is to avoid
  over-allocating, not to bound a frame.
- Storage (decided 2026-10-24 by the maintainer, over the group storage
  benchmark, [moq-dev/moq#6627](https://github.com/moq-dev/moq/pull/6627)):
  the lock-free append-only log (`kio::log`) is a group copy's
  tail run, from a base that only advances.
  It landed in [moq-dev/moq#6782](https://github.com/moq-dev/moq/pull/6782)
  (d854bf98b1), ahead of Front eviction, including `log::Writer::evict`
  advancing the base ([`rs/kio/src/log.rs`](/rs/kio/src/log.rs)). A ring buffer was rejected: an
  uncapped group has no size to give it. Numbers are in #6782 (the former
  `kio-channel-contention` epic was retired into [relay-fast-path](/quest/0.24/relay-fast-path/README.md)).
  Accepted 2026-11-03 (maintainer), from the lock profiles in
  [moq-dev/moq#7742](https://github.com/moq-dev/moq/pull/7742): no
  lock-contention regression attributable to #6782. The pre-epoch run on
  `nixos2` shows the same `GroupState` wait stack (709 µs) as the epoch run on
  `desktop` (599 µs). The figures come from different hosts and are not
  comparable; no quiet same-host repeat was completed.
- Readers pin nothing: reads refresh recency as today. Within a group,
  victims go front to back.
- Whole cold groups are still evicted first. A group loses part of itself
  only when it is the protected live edge or is being read. (Superseded
  2026-12-06 by Tier 3 -> Tier 4 -> Tier 2 -> Tier 1b -> Tier 1a eviction on
  reflyable copies in [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988).)
- Over moq-transport, a flight starts only at an object boundary; a reader
  inside a shed object refreshes or gets `Evicted`.
- `GroupTooLarge` and `FrameTooLarge` stay, raised only when an allocation
  can't be satisfied.
- The byte offset goes on the current lite wip version (lite-07-wip today);
  the lite-07 cut does not wait on it. Decided 2026-10-27 (maintainer): wire
  quests target whichever wip is current when they land, so
  Byte holes waited only on Front eviction and Flights. If lite-07 is cut first, lite-07 peers start flights
  only at frame boundaries, over lite-07's transport frame offsets, which
  allow a fill to start without the shed prefix (decided 2026-10-25,
  maintainer: the application API stays whole-group).
- JS flights landed in [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990). Docs change inline: the lite draft, `doc/concept`,
  the relay cache docs, the JSON and moq-net compression docs, and the e2ee
  draft's 32 MiB interop cap. The
  [m1 compression migration](https://github.com/moq-dev/moq/pull/7046) deleted the flate packages. There is no new page.

A flight's fill is the `track::Requests` fill (`track::FillGroups`). A handler serves a range by writing into a
group producer bounded to that range, the same API as a live write, so an
origin can regenerate data from disk or an archive.

Most of the end-to-end test landed in
[moq-dev/moq#7944](https://github.com/moq-dev/moq/pull/7944)
(`rs/moq-net/tests/integration/flights.rs`): a relay chain carries one live
group past its 32 MiB tail, a late joiner replays it through a flight and
hands over to the live copy over lite, and over moq-transport the live
group's replay is refused and a finished group's replays. This epic still
owns the rest: a long compressed group through a small cache pool with a
plain reader on a legacy wire, which
[moq-dev/moq#6993](https://github.com/moq-dev/moq/pull/6993) covered only at
the model layer (maintainer, 2026-10-30).
