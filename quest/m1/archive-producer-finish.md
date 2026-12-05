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

Decided 2026-12-05 (maintainer): ✅ one quest covering both capabilities, in
m1, as additive work before the `0.22.0` cut (rejected: two quests; m3, where
m1's 2026-11-28 rule would otherwise put unclaimed additive work). The
[questline](/quest/README.md) lists it among that rule's exceptions.

### Finish on request

The issue's three steps, fitted to the recorded `.end` rules
([drop-track-abort](/quest/m2/drop-track-abort.md): a track's `end` is only
ever a clean `End::Finish(At)`, and `.end` follows every track's `end`):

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
   Every track the prefix holds gets an `end`, including stored tracks this
   run never saw listed, since the host declared the whole archive done; then
   `.end` is written. A track whose recorder already returned its source's own
   end keeps that end.

A finish racing the source's end writes each marker once (the producer
already writes markers in one place, after every recorder returned). A finish
requested before `run()` lists anything, or while TRACKS is refused with not
found, still loads the prefix and marks every track it holds; an empty prefix
gets nothing, since a reader refuses one anyway. A finished prefix is sealed: a later producer on it records nothing,
as for any `.end`. Dropping the future still stops without markers.

The API shape is open, under `## Waiting`, pending the brainstorm in
[#10732](https://github.com/moq-dev/moq/issues/10732).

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
which is what detects a conflicting writer (rejected: requiring `exclusive`,
which makes S3 and GCS hosts give up conflict detection to use lifecycle
expiry; a conditional `If-Match` overwrite, whose store support varies and
which adds ETag bookkeeping to resume).

The option, `Config::info_refresh: Option<Duration>` (off by default, name
open to the implementer): a recorder about to store an object rewrites
its track's `.info` first when its last `.info` write is older than the
interval, on `kio::clock` time. A resumed track's `.info` age is unknown, so
its first object rewrites it. A recorder about to return its end to `run()`
(source end or finish) rewrites `.info` first if it stored an object since the
last rewrite, so a cleanly ended archive's `.info` expires no earlier than its
objects. While recording, and after a crash, a track's `.info` can expire up
to one interval before its newest object: a track that goes idle just before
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
interval of its tail. A skipped track's `.info` can come back, since the
refresh rewrites an idle track's `.info` before its next object, so each
refresh rechecks every track it is not serving yet, as `refresh` already does;
a track already served when its `.info` expires keeps serving from what it
read, as its objects expire through the existing pruned path. The producer's
resume keeps refusing such a track with `Error::NotFound`, since resuming a
prefix that old is not a supported case.

### Tests

On a paused clock in `producer/tests.rs`, using `mock.rs` for PUT counts:

- A finish mid-group, before `flush` elapses, stores every frame received,
  writes the mid-group `end` and `.end`, and a `Consumer` on the prefix ends
  the track there with every stored frame readable.
- A finish racing each track's source end writes each `end` and `.end` once.
- A finish while a recorder waits on a gap returns without waiting for it.
- A finish with a stored track the listing never names writes its `end`.
- `.info` is rewritten once per interval while objects flow, not while the
  track is idle, before a clean `end`, and on the first object after resume;
  a resumed `.info` holding an unknown member is rewritten byte-identically.
- A `Consumer` on a prefix with one track reduced to its `end`, and one track
  with objects but no `.info`, skips both and serves every other track, at open
  and on a refresh that first lists them, and serves a skipped track once a
  later refresh finds its `.info` again.
- `producer/backends.rs` runs a refreshing recording on the S3 adapter
  (`s3s`) in create-only and `exclusive` mode, so the overwrite is proven on a
  real S3 code path, not only on `InMemory`.

Public API: additive (a finish entry point, and one `Config` field with its
`with_` setter); `Consumer` stops refusing an archive with a track missing its
`.info`, a behavior change.
Stored format: none. Wire: none.

## Waiting

- Maintainer: How should a host ask a `moq_archive::Producer` to finish? Today `Producer::run(self)` is the only entry and dropping its future is the only stop; every option keeps `run()` and the drop behavior. The maintainer is brainstorming it in [#10732](https://github.com/moq-dev/moq/issues/10732).
  - A finish handle (Recommended) - `Producer::finisher(&self) -> producer::Finisher`, taken before `run()`, whose `finish(self)` asks `run()` to flush and mark; additive, matches moq-net's `finish()` on handles, and works from sync code or another task
  - A finish signal on the builder - `Producer::finish_on(self, signal: impl Future<Output = ()> + Send + 'static) -> Self`, like axum's graceful shutdown; additive and composes with a cancellation token, but a sync caller needs a channel to make a future
  - Change `run` to take the signal - `run(self, finish: impl Future<Output = ()>)`; one entry point, but breaks every `run()` caller after the cut, so it would move to m2 and gate `0.22.0`

## Closes

- [#10703](https://github.com/moq-dev/moq/issues/10703)

## Related

- [Drop track abort](/quest/m2/drop-track-abort.md) - records that a track's `end` is only a clean finish, which a requested finish writes
- [Finished replay settles when its newest group was dropped](/quest/m3/archive-finish-pruned-newest.md) - the replay side of a clean `end`, including over lifecycle-expired history
