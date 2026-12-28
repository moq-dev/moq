# Migrating moq-archive

How to update your code for each breaking change, newest first.

## 0.0.33 -> 0.0.34

### `Producer::run` returns a `Summary` ([#14722](https://github.com/moq-dev/moq/pull/14722))

`Producer::run` returns `Result<producer::Summary>` instead of `Result<()>`. A caller that needs only success drops the value: `producer.run().await?;` compiles unchanged as a statement, while a tail expression or a stored `JoinHandle<Result<()>>` needs the new type or `.map(drop)`.
Read where each track cleanly ended with `Summary::end(track)` or `Summary::tracks()` instead of parsing the prefix's `end` objects. To hand a live broadcast to a successor under a fresh prefix, start it with `Config::with_starts(&summary)`.

```rust
let summary = moq_archive::Producer::new(store, broadcast, config.clone()).run().await?;
let successor = config.with_starts(&summary);
```

## 0.0.25 -> 0.0.26

### Record with `Producer` and serve with `Consumer` ([#6160](https://github.com/moq-dev/moq/pull/6160), [#6262](https://github.com/moq-dev/moq/pull/6262), [#6517](https://github.com/moq-dev/moq/pull/6517))

The object-level API is gone: `Key`, the `segment` module (`Object`, `Group`, `Frame`, also re-exported at the root), the public `store` module with `store::list::{Query, Entry, Page}`, and every `Store` method but `new` and `prefix` (`inner`, `path`, `put_info`, `get_info`, `put_groups`, `get_groups`, `put_segments`, `get_segments`, `delete`, `list`, `list_paginated`). Name the store `moq_archive::Store`. The object layout is described in the crate docs and is not an API.
Record a broadcast with `Producer::new(store, broadcast, Default::default()).run().await?`, taking a `moq_net::broadcast::Consumer`: it subscribes every track, writes the objects, and resumes a prefix it already wrote. `producer::Config::with_dvr` deletes superseded objects.
Serve one with `Consumer::open(store, broadcast, Default::default()).await?`, taking a `moq_net::broadcast::Producer`: every stored track exists once it returns, so announce the broadcast, then `run().await?`, which serves older groups from the store on demand.
Keep your own `ObjectStore` handle to list or delete objects yourself.

```rust
let store = moq_archive::Store::new(object_store, "recordings/demo");
moq_archive::Producer::new(store, broadcast, Default::default()).run().await?;
```

### Recording format version 2 replaces version 1 ([#8932](https://github.com/moq-dev/moq/pull/8932))

0.0.25 wrote version 1, which this release refuses. Start a new recording prefix and keep a 0.0.25 reader to serve retained version 1 archives. Archives written by development builds of the earlier experimental layouts also need a fresh prefix.
Version 2 objects preserve declared group ends, and a track's `.info` is at version 2 too. A reader refuses any other version with `Error::Version`, which reports the rejected version.
`Info::version` is removed, and `Info` no longer implements `Serialize`/`Deserialize`: use `Info::encode`/`Info::decode`. `Info` is `#[non_exhaustive]`, so build it with `Info::new`.
`Info::priority` and `Info::new` take a signed `i8` priority, higher first, with 0 unset, rather than the moq-lite byte. Subtract 128 from an old byte to keep its wire priority.
`Info::timescale` is `Option<moq_net::Timescale>` instead of `u64`, and `Info::new(priority, timescale)` takes one: `Some(moq_net::Timescale::new(scale)?)` for a timed track, or `None` for an untimed one, whose frames store no timestamps.

### `Error` variants ([#6262](https://github.com/moq-dev/moq/pull/6262), [#6517](https://github.com/moq-dev/moq/pull/6517), [#9924](https://github.com/moq-dev/moq/pull/9924))

`Error::Bounds`, `Error::Directory`, and `Error::Pagination` are removed with the APIs that returned them.
`Error::Priority` carries `i8` priorities, and `Error::TimescaleMismatch` carries `Option<moq_net::Timescale>`.
`Error` no longer implements `PartialEq`/`Eq`: compare with `matches!`. `Moq(moq_net::Error)`, `Timing`, and `Source(String)` are new.

### `object_store` is not re-exported ([#8247](https://github.com/moq-dev/moq/pull/8247))

`moq_archive::object_store` is removed. Depend on `object_store` 0.14 and import it directly.
