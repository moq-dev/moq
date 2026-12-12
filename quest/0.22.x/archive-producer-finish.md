# [M] moq-archive producers finish on request and keep .info alive under lifecycle expiry

## Goal

A host can finish a `moq_archive::Producer` before its broadcast ends, and the
prefix then reads exactly like one whose broadcast ended: every frame received
before the request is stored, each track has its `end`, and the prefix has
`.end`. Today the only stop is dropping `run()`'s future, which loses up to
`Config::flush` (4 s by default) of buffered frames and every marker, so the
archive reads as still growing even though the host stopped it on purpose
(for example, a recording rule turned off while the publisher stays live).

Separately, a producer can rewrite each track's `.info` while it stores
objects, so a store whose lifecycle rules expire every object by its own age
(S3, GCS, R2, and B2 all do) never expires a long recording's `.info` while
newer objects of its track remain. A track without `.info` is unreadable, and
its resume fails with `Error::NotFound`.

Non-goals: changing the stored format or what `end` and `.end` mean, finishing
a single track, pruning by the producer (that is `Config::dvr`), and changing
what `moq export archive` does on a shutdown signal.

## Plan

Decided 2026-12-05 (maintainer): ✅ one quest covering both capabilities, as
high-priority additive work (rejected: two quests; deferring it with other
unclaimed additive work). It lives in `0.22.x`, where the
[milestone re-split](/quest/0.22.0/resplit-milestones/README.md) places archive
finish work that downstream hosts wait on.

### Finish on request

The issue's three steps, fitted to the recorded `.end` rules
([moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492): a track's
`end` is only ever a clean `End::Finish(At)`, and `.end` waits only on the
stored tracks a run never listed, each of which needs an `end`):

1. Stop at once: every recorder stops reading its subscription, including a
   group it is waiting on, and the listing stops adding tracks.
2. Flush: each recorder closes its building object and performs its owed
   writes (`Track::close` then `Track::write` in `producer/track.rs`), exactly
   as a source end does.
3. Mark: each track's `end` is `End::Finish` at the exclusive position just
   past its last stored frame or stored group-end record, the position resume
   reads back with `Object::next()`. It is not the recorder's `next` cursor,
   which moves past a group that ended (aborted, or past max age) without
   storing its end, so finishing now and finishing after a restart would
   otherwise disagree. A stop
   mid-group gives a mid-group end such as `{"finish":{"group":5,"frame":3}}`,
   which `track::Producer::finish_at` already replays as group 5 capped at
   frames 0 to 2. A track with `.info` and no object ends at `{0, 0}`.
   Every track the prefix holds without an `end` gets one at its stored
   position, including stored tracks this run never saw listed and a listed
   track whose recorder returned none, since the host declared the whole
   archive done; then `.end` is written. Every `end` that already exists stays
   unchanged: one an earlier run stored on a track this run never listed, and
   one a recorder returned from its source. With `.info` refresh on, a finish also rewrites the
   `.info` of each stored track this run never recorded before writing its
   `end` (bytes from the resume GET), since an earlier run may have stored
   objects after its last rewrite.

A finish racing the source's end writes each marker once (the producer
already writes markers in one place, after every recorder returned). A finish
requested before `run()` lists anything, or while TRACKS is refused with not
found, still loads the prefix and marks every track it holds; an empty prefix
gets nothing, since a reader refuses one anyway. A finished prefix is sealed: a later producer on it records nothing,
as for any `.end`. Dropping the future still stops without markers.

Decided 2026-12-06 (maintainer,
[comment](https://github.com/moq-dev/moq/pull/10730#issuecomment-7463248811)):
✅ a finish handle, `Producer::finisher(&self) -> producer::Finisher`, taken
before `run()`, whose `finish(self)` asks `run()` to flush and mark; additive,
matches moq-net's `finish()` on handles, and works from sync code or another
task (rejected: a finish signal on the builder,
`Producer::finish_on(self, signal: impl Future<Output = ()>) -> Self`, which
needs a channel from sync callers; changing `run` to take the signal, which
breaks every `run()` caller and so cannot ship in a `0.22.x` patch). Dropping
the `Finisher` without calling `finish` requests nothing. The brainstorm in
[#10732](https://github.com/moq-dev/moq/issues/10732) fed this pick.

### `.info` refresh

`.info` is written once and its age is its upload time, so under an age-based
lifecycle rule it expires first while every newer object of its track stays.
Decided 2026-12-05 (maintainer): ✅ rewrite on object writes when due, plus
once before a clean end, with no timer (rejected: a wall-clock timer per
track, which adds a timer loop and PUTs for idle tracks; rewriting after every
object, which doubles PUTs and keeps `.info` no older than the newest object
only for completed object-and-rewrite pairs, since a run dropped between the
two leaves the same gap; no producer option, which makes every host list
tracks and re-PUT on its own timer, racing the producer's create). ✅ When the
producer is create-only (not `Config::exclusive`), the rewrite is a plain
overwrite of the identical stored bytes; the first write stays create-only,
as today, refusing a stored `.info` with other properties (object creates are
what catch a second writer with the same properties) (rejected: requiring `exclusive`,
which makes S3 and GCS hosts give up conflict detection to use lifecycle
expiry; a conditional `If-Match` overwrite, whose store support varies and
which adds ETag bookkeeping to resume).

The option, `Config::info_refresh: Option<Duration>` (off by default, name
open to the implementer): a recorder about to store an object rewrites
its track's `.info` first when its last `.info` write is older than the
interval, on `kio::clock` time. A resumed track's `.info` age is unknown, so
a resumed track holding objects owes a rewrite from the start, paid by its
first object or its end, whichever comes first. A recorder about to return its
end to `run()` (source end or finish) rewrites `.info` first if it owes one (it
stored an object since the last rewrite, or resumed holding objects and has
not rewritten yet), so a cleanly ended track's `.info` is no older than its
newest object. That bounds when `.info` becomes eligible to expire, not the
order a store deletes keys: lifecycle rules expire in batches with no promised
order, so `.info` can still vanish shortly before its same-batch objects.
While recording, and after a crash, a track's `.info` can expire up
to one interval, plus that object's upload time, before its newest object: a track that goes idle just before
its next rewrite keeps that gap until the run ends. An idle track writes
nothing otherwise. The rewrite PUTs the exact bytes already stored (kept from
the create, or from the GET on resume and on a create that found the object),
so it keeps every member those bytes hold; `.info` never changes for a track,
so a concurrent writer replacing it is outside the format. The existing "a resumed `.info` is never rewritten" comment in
`Track::properties` changes to say why a byte-identical rewrite is safe.
Document the option and the bound in the crate docs and in
`doc/concept/archives.md`'s retention paragraph.

### Reading an expiring archive

Under lifecycle expiry, a track's whole directory expires on its own
schedule: a track that ended early in a long broadcast loses its objects and
`.info` while its `end`, written when the broadcast ended, stays. Today
`Consumer::open` and its refreshes fail the whole archive on a track without
`.info` (`consumer/index.rs`, `info`), so one expired track would make every
other track unreadable, refresh or not.

Decided 2026-12-05 (maintainer): ✅ `Consumer` skips any track directory whose
`.info` is gone, as expired, and serves the other tracks (rejected: skipping
only a directory holding just `end`, which keeps refusing media without `.info`
as corruption but lets one idle track inside the refresh gap fail every track,
so it is safe only with a host lifecycle rule that keeps `.info` while its
track's media is visible; keeping the refusal, which makes a lifecycle-expiring
archive unreadable once its first early-ended track expires). The producer
always writes `.info` before any other key of its track, so only expiry or
manual deletion gets here, and the refresh bounds what a track loses to one
interval of its tail. Decided 2026-12-06 (maintainer, same comment): ✅ a
skipped track's `.info` can come back, since the producer rewrites an idle
track's `.info` before its next object, so each refresh rechecks every listed
track it is not serving yet, as `refresh` already does, at one GET per expired
track per refresh (rejected: remembering a skipped track, which hides a
restored track until the reader reopens the archive).
A missing `.info` is confirmed by a listing of the track directory, never by
a failed GET alone: a prefix-scoped B2 key answers a GET of a missing key with
403, which is neither proof of expiry nor safe to fail the whole archive on.
The probe stays a GET, and only a failed one lists, as `index::pruned` confirms
a missing object: the track is skipped only when the listing ends without
`.info`, and a listing that holds it lets the GET's error stand, as today.
Listing `.info` itself as a prefix would not do, since some stores list a
prefix as a directory and find nothing. A track already confirmed missing is
rechecked by GET alone on later refreshes, where a failed GET only keeps it
skipped, so an expired track with media left costs one GET per refresh, never
a listing of that media each time; a track already served when its `.info` expires keeps serving from what it
read, as its objects expire through the existing pruned path.

The producer's resume skips a track directory whose listing holds no `.info`,
as expired: it gets no recorder state, no finish `end`, and does not hold back
`.end`. Otherwise a track that left the listing early in a continuous
recording blocks every restart once its `.info` expires, which the refresh gap
and lifecycle batches in no fixed order both allow while its media remains.
With no object left (only its `end`, or nothing), the track may return: resume
notes a surviving `end` only so a recorder for the returning track deletes it
before creating `.info` (the reverse of today's order for a stored track,
whose `.info` already exists); it is never the track's end, so a refused
subscription returns none. Otherwise a returning track that later aborts would
replay the stale `end` as its clean end. With objects left, a recorder for that
track fails `run()` with `Error::NotFound` only if this run lists it, since a
fresh `.info` beside objects it cannot vouch for is unsafe.

### Tests

On a paused clock in `producer/tests.rs`, using `mock.rs` for PUT counts:

- A finish mid-group, before `flush` elapses, stores every frame received,
  writes the mid-group `end` and `.end`, and a `Consumer` on the prefix ends
  the track there with every stored frame readable.
- A finish racing each track's source end writes each `end` and `.end` once.
- A finish while a recorder waits on a gap returns without waiting for it.
- A finish with a stored track the listing never names writes its `end`,
  and keeps an `end` such a track already has, even one past its stored
  position.
- `.info` is rewritten once per interval while objects flow, not while the
  track is idle, before a clean `end`, and on the first object after resume;
  a resumed track holding objects that ends or finishes before storing one
  still rewrites it; a resumed `.info` holding an unknown member is rewritten
  byte-identically.
- A `Consumer` on a prefix with one track reduced to its `end`, and one track
  with objects but no `.info`, skips both and serves every other track, at open
  and on a refresh that first lists them, and serves a skipped track once a
  later refresh finds its `.info` again, including with `Mock::deny_missing`
  so a GET of the missing `.info` would answer 403; a track already skipped
  is rechecked without a listing.
- Resume and finish on a prefix with one track directory reduced to its `end`
  and one with objects but no `.info` skip both and write `.end`; a run that
  lists the second fails with `Error::NotFound`; a returning track whose
  directory held only a stale `end` deletes it before creating `.info`.
- A finish that restarts a producer only to seal a prefix rewrites each stored
  track's `.info` when refresh is on.
- `producer/backends.rs` runs a refreshing recording on the S3 adapter
  (`s3s`) in create-only and `exclusive` mode, so the overwrite is proven on a
  real S3 code path, not only on `InMemory`.

Public API: additive (`Producer::finisher` with `producer::Finisher::finish`, and one `Config` field with its
`with_` setter); `Consumer` stops refusing an archive with a track missing its
`.info`, and the producer's resume stops refusing a track directory without
`.info` unless this run lists that track, both behavior changes.
Stored format: none. Wire: none.

## Closes

- [#10703](https://github.com/moq-dev/moq/issues/10703)

## Related

- [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) - made a track's `end` only a clean finish, which a requested finish writes
- [Finished replay settles when its newest group was dropped](/quest/0.22.0/archive-finish-pruned-newest.md) - the replay side of a clean `end`, including over lifecycle-expired history
