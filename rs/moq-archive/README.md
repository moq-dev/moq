[![Documentation](https://docs.rs/moq-archive/badge.svg)](https://docs.rs/moq-archive/)
[![Crates.io](https://img.shields.io/crates/v/moq-archive.svg)](https://crates.io/crates/moq-archive)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-archive

MoQ broadcast archives on any
[`object_store::ObjectStore`](https://docs.rs/object_store).

`Producer` records every track of one broadcast under a key prefix, with no
catalog dependency: it lists the tracks with TRACKS and subscribes to each,
cutting objects by size and time and keying them by group and frame. A lost
group becomes a gap. If the store refuses a track, the producer logs the error
and continues recording the others without marking the refused track complete.
A restarted producer resumes each track where it stopped, and an optional DVR
window prunes old objects. The host picks the prefix and runs one producer per
broadcast.

`Producer::run` returns a `Summary` of where each track ended. To hand a live
broadcast to a successor under a fresh prefix, start it there with
`producer::Config::with_starts`.

A host running many producers can bound the memory they hold together, per
group, and each with `producer::Config::with_budget`. At its limit a track
stores what it has and waits to read on.

`Consumer` serves a stored prefix back as an ordinary broadcast: every track,
the archived catalog included, with its original groups, frames, timescale,
and priority. Each track is live from its newest stored group, older groups
are fetched from the store on request, and a growing archive is followed until
its producer marks it complete.

```bash
cargo add moq-archive object_store
```

```rust
use object_store::memory::InMemory;

// `broadcast` is a `moq_net::broadcast::Consumer`.
let store = moq_archive::Store::new(InMemory::new(), "recordings/demo");
moq_archive::Producer::new(store.clone(), broadcast, Default::default()).run().await?;

// `served` is an `origin::Route`'s broadcast, created hidden and announced once `open` returns.
let consumer = moq_archive::Consumer::open(store, served, Default::default()).await?;
consumer.run().await?;
```

See [docs.rs/moq-archive](https://docs.rs/moq-archive) for the object layout.
