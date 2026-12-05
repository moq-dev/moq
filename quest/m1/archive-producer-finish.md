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

The API shape is open, under `## Waiting`.

### `.info` refresh

`.info` is written once and its age is its upload time, so under an age-based
lifecycle rule it expires first while every newer object of its track stays.
The proposed option, `Config::info_refresh: Option<Duration>` (off by default,
name open to the implementer): a recorder about to store an object rewrites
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
`doc/concept/archives.md`'s retention paragraph. The trigger and the write
mode are open, under `## Waiting`.

### Reading an expiring archive

Under lifecycle expiry, a track's whole directory expires on its own
schedule: a track that ended early in a long broadcast loses its objects and
`.info` while its `end`, written when the broadcast ended, stays. Today
`Consumer::open` and its refreshes fail the whole archive on a track without
`.info` (`consumer/index.rs`, `info`), so one expired track would make every
other track unreadable, refresh or not. How a reader treats such a track is
open, under `## Waiting`; the producer's resume keeps refusing it either way,
since resuming a prefix that old is not a supported case.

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
  with objects but no `.info`, behaves as the reader decision below picks
  while serving every other track.
- `producer/backends.rs` runs a refreshing recording on the S3 adapter
  (`s3s`) in create-only and `exclusive` mode, so the overwrite is proven on a
  real S3 code path, not only on `InMemory`.

Public API: additive (a finish handle or signal, and one `Config` field with
its `with_` setter); the reader decision may change what `Consumer` refuses.
Stored format: none. Wire: none.

## Waiting

- Maintainer: How should a host ask a `moq_archive::Producer` to finish? Today `Producer::run(self)` is the only entry and dropping its future is the only stop. Every option keeps `run()` and the drop behavior.
  - A finish handle (Recommended) - `Producer::finisher(&self) -> producer::Finisher`, taken before `run()`, whose `finish(self)` asks `run()` to flush and mark; additive, matches moq-net's `finish()` on handles, and works from sync code or another task
  - A finish signal on the builder - `Producer::finish_on(self, signal: impl Future<Output = ()> + Send + 'static) -> Self`, like axum's graceful shutdown; additive and composes with a cancellation token, but a sync caller needs a channel to make a future
  - Change `run` to take the signal - `run(self, finish: impl Future<Output = ()>)`; one entry point, but breaks every `run()` caller after the cut, so it would move to m2 and gate `0.22.0`
- Maintainer: What triggers a track's `.info` rewrite under `Config::info_refresh`? A lifecycle rule expires each object by its own upload time, so `.info` must be rewritten at least as recently as the track's newest objects, minus whatever gap the host accepts.
  - On object writes, when due (Recommended) - before storing an object, rewrite `.info` if its last write is older than the interval, and once more before a clean `end`; no timer and nothing written while a track is idle, but a track idle since just before its next rewrite (or a crashed run) can have `.info` expire up to one interval before its newest object, which the reader decision below must tolerate
  - A wall-clock timer per track - rewrites every interval even while idle; same bound, but adds a timer loop and PUTs for tracks with nothing newer to outlive
  - After every object write - rewriting `.info` just after each object keeps it never older than the track's newest object, so no gap, but doubles the PUT count
  - No producer option - the host re-PUTs `.info` itself on its own schedule; needs a listing of tracks and a timer loop in every host, and races the producer's own create
- Maintainer: How is the refresh written when the producer is create-only (not `Config::exclusive`)? The first write stays create-only either way, which is what detects a conflicting writer.
  - Plain overwrite of the stored bytes (Recommended) - the rewrite is byte-identical to what is stored, so the create-only guard has nothing left to protect; works on every store, both modes
  - Require `exclusive` - refuse `info_refresh` without it at `run()`; simplest to reason about, but forces S3 and GCS hosts to give up conflict detection to use lifecycle expiry
  - Conditional overwrite (`If-Match` on the stored ETag, `PutMode::Update`) - also detects a concurrent replacement, but store support varies and it adds the ETag bookkeeping to resume

- Maintainer: How does `moq_archive::Consumer` treat a track directory whose `.info` is gone? Under lifecycle expiry an early-ended track's `.info` and objects expire while its `end` stays, and under the recommended refresh trigger an idle track's `.info` can expire up to one interval before its newest object. Today either fails the whole archive.
  - Skip any track without `.info` (Recommended) - treat it as expired and serve the rest; the producer always writes `.info` first, so only expiry or manual deletion gets here, and the refresh bounds what a track loses to one interval of its tail
  - Skip only a directory holding just `end` - keeps refusing media without `.info` as corruption, but then one idle track inside the refresh gap fails every track, so it is safe only with the after-every-object trigger or a host lifecycle rule that keeps `.info` until its track's media expires
  - Keep refusing - simplest, but a lifecycle-expiring archive becomes unreadable once its first early-ended track expires, which defeats the refresh

## Closes

- [#10703](https://github.com/moq-dev/moq/issues/10703)

## Related

- [Drop track abort](/quest/m2/drop-track-abort.md) - records that a track's `end` is only a clean finish, which a requested finish writes
- [Finished replay settles when its newest group was dropped](/quest/m3/archive-finish-pruned-newest.md) - the replay side of a clean `end`, including over lifecycle-expired history
