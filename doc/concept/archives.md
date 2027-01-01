---
title: Archives
description: Record broadcasts into object storage and serve them back over MoQ
---

# Archives

`moq-archive` records broadcasts into any [`object_store`](https://docs.rs/object_store) backend (local files, S3, GCS, Azure) and serves them back as ordinary [moq-lite](/concept/moq-lite) broadcasts. Because it stores raw tracks without parsing payloads, media, catalogs, captions, and JSON data all record and replay identically.

Use [`moq export archive` and `moq import archive`](/bin/cli/archive) out of the box, or embed the [`moq-archive`](https://docs.rs/moq-archive) Rust crate.

## Discover and record

A recorder follows announcements under a prefix, discovers each broadcast's tracks via `TRACKS` (which requires `moq-lite-07`, the default, across hops), and subscribes to every stream track from history onward:

- **One prefix per stream identity**: store each publisher run under its own prefix (`moq export archive` uses `<broadcast>/@<token>` automatically). Restarting an interrupted recorder on the same stream identity resumes where it left off, though a prefix finished with an `.end` marker records nothing more; never append a new stream run onto an old prefix.
- **Stream tracks only**: unreliable datagram tracks are live-only and not recorded. Referenced sibling broadcasts (catalog `include`) must be recorded separately.
- **Optional DVR pruning**: configure a retention window (`--retention 1h`) to delete old objects continuously while recording, or use bucket lifecycle rules for cold expiry (when using lifecycle rules on long recordings, configure `moq_archive::producer::Config::info_refresh` well below the lifecycle window so each track's `.info` object is rewritten periodically; this is best-effort because expiry order is not guaranteed and a crash can leave `.info` behind by up to one interval, causing consumers to skip the track if `.info` expires first).
- **Conditional create**: writes use `If-None-Match: *` by default so two recorders cannot corrupt the same prefix (stores without conditional PUT, such as Backblaze B2, require `moq_archive::producer::Config::exclusive` in Rust).
- **Bounded memory**: each track builds an object of up to 32 MiB in memory, so a Rust host recording many broadcasts should share one `moq_archive::producer::budget::Budget` between its producers through `Config::budget`. It limits all of them together, each group the host names, and each producer. A track at its limit stores its object early, then waits to read on, and the recording has a gap only if the source's cache evicts what it has yet to read.

## Serve from a host

`moq import archive` (or `moq_archive::Consumer`) republishes a stored prefix as a live broadcast under a new identity. Relays route it like any other broadcast; they never query object storage directly.

- Each track starts live at its newest stored group (following a still-growing recording until it ends, listing the store only while something reads it; a track that never recorded its own end then ends just past its newest stored group) and serves any older group on demand by time or group start with no `max_age` expiry.
- Readers cost only what they read: opening an archive downloads no media, a metadata-only reader downloads the small table at the front of each object, and a payload reader downloads the groups it asks for, plus the table of the track's newest object. A fetch limited to a group's first frames downloads only those, except of the newest group, which is always read whole.
- Because the archived catalog is an ordinary track, [`moq export hls`](/bin/hls) serves its newest `--window` (16 s by default, at most 256 segments), the whole recording, or any range of it, with no second stored copy.
- [`@moq/watch`](/lib/js/watch) rewinds a live player into it: name the served path as its `archive`, and DVR seeks past the live track's `max_age` play from there, aligned by the catalog's `sync.clock`, until playback returns to live.
- Serving an archive exposes historical tracks on demand; it is not paced real-time playout from the beginning, and does not automatically replace a live path when a live publisher disconnects.
