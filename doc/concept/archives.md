---
title: Archives
description: Record every listed track into an object store and serve it back as a broadcast
---

# Archives

`moq-archive` records a broadcast into any
[`object_store::ObjectStore`](https://docs.rs/object_store), then serves the
stored prefix back as an ordinary [moq-lite](/concept/moq-lite) broadcast.
It records tracks without interpreting their payloads, so a catalog, media,
chat, and application data follow the same path. No catalog or archive pointer
is needed to record or serve one.

Use [`moq export archive` and `moq import archive`](/bin/cli#archive) for a
ready-made host, or embed the Rust
[`Producer`](https://github.com/moq-dev/moq/blob/main/rs/moq-archive/src/producer/mod.rs) and
[`Consumer`](https://github.com/moq-dev/moq/blob/main/rs/moq-archive/src/consumer/mod.rs).
The host owns broadcast discovery, storage credentials, recording prefixes,
retention policy, and the paths where recordings are published.

## Discover and record

The host follows ANNOUNCE to find broadcasts under a path prefix and runs one
`archive::Producer` per broadcast. An announcement can also advertise a service
prefix without enumerating its broadcasts, so it is not an inventory of every
path that service could answer. See [discovery](/concept/moq-lite#discovery).

Each producer uses TRACKS to discover that broadcast's tracks, including ones
added later, and opens an ascending SUBSCRIBE for each. TRACKS lists tracks the
publisher exposes, not tracks served only on request. It does not select from
the media catalog or follow its references into other broadcasts: the host
must record those broadcasts separately too.

Across our publishers and relays, track discovery needs **moq-lite 07
(`moq-lite-07`) on every hop**. Older moq-lite versions cannot list
tracks, and our moq-transport publishers refuse SUBSCRIBE\_TRACKS. Rust can list
a third-party moq-transport publisher that supports that request, but that
does not make a moq-transport hop through our publishers support recording.
Every default version set prefers moq-lite 07, so a hop falls back only where
one end predates it or a [`listen.version`](/bin/relay/config#listen) or
`connect.version` list leaves it out.

Recording asks for history: everything the publisher still caches, delivered in
full and bounded only by the publisher's max age. Groups are stored in start
order. A group the track still owes waits for the publisher's verdict: it is a
gap once the publisher drops it or newer content runs its max age ahead, so a
gap cannot stall later groups; one the publisher skipped or dropped is never
waited for. Only stream tracks are recorded: a datagram track is live-only, so
an archive's playback never includes it. An archive cannot recover content
already lost or evicted before it subscribed.

Pick a distinct store prefix for each publisher identity, such as its broadcast
path and [identity](/concept/identity). Restarting a recorder on the same identity
and prefix resumes after each track's last stored frame, with whatever the publisher
still caches from there: an interruption longer than its max age leaves a gap. A prefix already marked complete
records nothing. Never append a new publisher run that restarts its
group starts to an old prefix. `moq export archive` makes this choice for you.

## What the store holds

Tracks have separate directories, with each track name percent-encoded as one
segment. Within one broadcast prefix:

- Each track's `.info` stores its timescale, when timed, and priority.
- Data objects are keyed by their first group's start and frame index. On a
  timed track a group's start is its time, so the sorted key listing is the
  index, with no manifest or timeline object.
- Each track's `end` records the final position of a clean end. A track that
  stopped without finishing has none, and replay ends it cleanly after its
  newest stored group, so everything recorded stays playable. The broadcast's
  `.end` marks the recording complete.

Objects coalesce content by duration, using media time for timed tracks and
wall time for untimed ones. A flush deadline also stores idle tracks, splitting
long groups between frames when needed. Groups, frame positions, timestamps,
and payloads survive storage.
Run one recorder per prefix. Resuming needs read-after-write LIST consistency:
before restarting, ensure LIST sees the previous recorder's writes, or record to a
fresh prefix when you cannot. A finishing recorder infers the end from the media it can see.
The recorder writes `.info`, data objects and inferred ends
create-only (`If-None-Match: *` on S3), so a collision with different content fails.
A store without conditional create, such as Backblaze B2, refuses those writes:
there, a Rust host that guarantees each prefix has only one recorder at a time,
with every write of an earlier one settled, sets `producer::Config::exclusive`,
which writes with plain PUTs and gives up that detection. `moq export archive`
always writes create-only, so it needs conditional create. The recorder learns
what a prefix holds by listing it, so a store that refuses a missing key's GET
instead of reporting it missing works too.
With DVR pruning enabled, old superseded objects are deleted after the retention
window and grace. Each track keeps its newest media object and any group-end
record that follows it. Pruning runs while the recorder runs. Once it stops,
objects stay until something else deletes them, such as a store lifecycle rule,
which expires each object by its own age. A track's `.info` and newest object
are written once, so a Rust host using such a rule sets
`producer::Config::info_refresh` to have the recorder rewrite both, byte for
byte, each interval while the broadcast is recorded, idle tracks such as a
catalog included, while older objects expire on schedule. Rewrites stop once
the broadcast ends or the recording is finished, so a finished archive expires
too. Keep the interval, plus upload time, below the rule's window. After a
crash, `.info` can still become eligible to expire up to one interval before
the track's newest object, and a rule deletes in batches with no promised
order. A server skips a track whose `.info`
is gone and serves the rest. A restarted recorder skips one too, but fails if
the broadcast still lists that track while its objects remain.

Version 2 recordings preserve a group's declared end, including when it arrives
during a pause after the last frame has been stored. Readers also decode version
3 objects, which record the groups the source declared skipped, inline and in
sibling `.skips/` records, while producers continue writing version 2 by default
until version 3 rolls out. Use an older reader for a version 1 recording. See the
[moq-archive rustdoc](https://docs.rs/moq-archive) for the storage format
supported by your installed version.

## Serve from a host

Older Hang recordings made before `GROUP_FIN` are unsupported if a video group ends
with an empty duration frame at the next group’s start. Replay or a historical
read can fail at that overlap. The archive preserves empty frames as recorded
and provides no conversion.

Create an output broadcast, call `archive::Consumer::open` with the stored
prefix and that broadcast's producer, then announce its publication and run the
consumer. Opening creates the stored tracks before the host announces them.
The host chooses the output path and a fresh identity, as
[`moq import archive`](/bin/cli#archive) does. A relay routes that publication
like any other broadcast; it does not look in object storage on a cache miss.

Each track starts live at its newest stored group and serves older groups
from storage when requested by their start. It advertises no max age, so the
source's live max age cannot make archived history stale. A growing recording is
periodically listed for new tracks and objects while something reads it. With no
readers it is not listed, and the next reader to arrive triggers a listing at
once. Each track is listed whole again as it grows, or once a read finds an
object gone, so a server attached to a pruned recording tracks what the store
retains. Once `.end` appears, refreshing stops and tracks end as recorded. Without it, including when a recorder stopped
early, the archive stays live. Fetching a last group without a declared end can
wait for more frames or a boundary. Empty or unrecognized prefixes are refused.

A group the recording holds nothing for reads the same live and later where
version 3 objects bound it: skipped where the source declared it skipped, even
when that skip was recorded after a server reported it not found, and not found
otherwise. Where a version 2 object bounds it, a live read passes over it as
skipped and a later read reports it not found.

A time range the served track's cache can't resolve is looked up from the stored
keys: its start reaches the stored group containing that time, however old, or
the oldest group the store still holds from its first frame when the time is
older, such as one retention pruned; its end stops just past the group
containing it. Serving
history is not paced playback from the beginning, and there is no automatic
switch from a live broadcast to its archive at the original path.

The archived catalog is an ordinary track. [HLS](/bin/hls) serves a recording
from its media tracks, numbered on the catalog's `sync.interval`, just as
it serves a live broadcast; a recording whose catalog declares no interval gets
no playlists unless the `moq-hls` export sets `Config::fallback_interval`. The [join interval](/concept/hang#catalog) describes HLS
segmentation, not archive discovery. Protected broadcasts are outside this archive workflow.
