# Migrating hang

How to update your code for each breaking change, newest first.

## 0.21 -> 0.22

### `catalog::Consumer` subscribes itself and returns timed catalogs ([#7736](https://github.com/moq-dev/moq/pull/7736), [#8907](https://github.com/moq-dev/moq/pull/8907))

`catalog::Consumer::new(track, delay)` takes the catalog track, a `moq_net::track::Consumer`, instead of a `track::Subscriber`, plus a `std::time::Duration` playout delay, and subscribes to it itself at the catalog priority.
Pass `broadcast.track(Catalog::DEFAULT_NAME)?` and `Duration::ZERO` to read only the newest catalog, as before; a nonzero delay yields every update in order, each until it falls `delay` behind the live edge. Hold an update read before its media reaches `.at`, and apply the first, a late one, or one on a scale-less track at once.
`poll_next` and `next` return `moq_json::Timed<Catalog<E>>`: read `.value` for the catalog and `.at` for when it takes effect.
`Catalog::subscribe(&broadcast)` keeps its shape and reads the newest, but now waits for the catalog track's info, so a refused or missing catalog fails there instead of on the first read. `Consumer::info()` (`poll_info`) returns that `moq_net::track::Info`; a consumer built with `new` surfaces a refusal from its first read.

```rust
// Before
let mut consumer = catalog::Consumer::new(broadcast.track(Catalog::DEFAULT_NAME)?.subscribe(subscription).await?);
let catalog = consumer.next().await?;
// After
let mut consumer = catalog::Consumer::new(broadcast.track(Catalog::DEFAULT_NAME)?, Duration::ZERO);
let catalog = consumer.next().await?.map(|timed| timed.value);
```

### The `sync` section replaces the root archive and clock ([#7652](https://github.com/moq-dev/moq/pull/7652), [#8977](https://github.com/moq-dev/moq/pull/8977))

`catalog::Archive`, `Catalog::archive`, `Catalog::clock`, and the `hang::timeline` module are gone.
`Catalog::sync` is a `catalog::Timeline` holding `clock: Option<catalog::Clock>` and `interval: Option<Duration>`, serialized as `sync.clock` and `sync.interval` (whole milliseconds) instead of a root `clock`.
Replace `catalog.clock` with `catalog.sync.clock`.
`sync.interval` promises that every audio and video track starts a group at least that often. Set it with `catalog.sync.interval = Some(gop)` and keep it fixed for the broadcast: an HLS or DASH export numbers its segments on that grid, so a broadcast without it is not HLS-renderable.
A root `archive` or `clock` written by an older publisher is ignored. A `null` or malformed `sync`, or a zero `interval`, refuses the catalog.
`catalog::MOQ_EPOCH_UNIX_MILLIS` is gone: the MoQ epoch is `moq_net::clock::EPOCH`, a `kio::clock::Wall`.

### Catalogs are refused whole when malformed ([#7035](https://github.com/moq-dev/moq/pull/7035), [#8920](https://github.com/moq-dev/moq/pull/8920), [#10686](https://github.com/moq-dev/moq/pull/10686))

Decoding refuses the whole catalog, instead of dropping or defaulting the bad part, for: a malformed rendition (a wrong-typed or out-of-range field, a known codec string without valid parameters, a container without a string `kind`, a zero dimension, sample rate, or channel count), a section of the wrong type or `null`, a repeated member, or one ID naming both a video and an audio rendition.
`Catalog::check_renditions` refuses the same in a catalog built by hand, with the new `Error::Zero` and `Error::DuplicateRendition`; `FromStr` and `Deserialize` run it too.
`UnknownContainer::kind()` returns `&str` instead of `Option<&str>`: drop the `Option` handling.
The `displayRatioWidth` and `displayRatioHeight` aliases are no longer read: write `displayAspectWidth` and `displayAspectHeight`.

### Compression moves to the track

`catalog::Compression`, the `compression` field on `JsonConfig` and `BinaryConfig`, `Catalog::COMPRESSED_NAME`, and `catalog::Consumer::compressed` are gone.
A compressed track is one name with `with_compression(Compression::Deflate)` on its `moq_net::track::Info`, and moq-net hands every reader plain frames, so read `catalog.json` with `Consumer::new` whether or not it is compressed.
`Catalog::default_track_info()` sets `Compression::Deflate`, so a publisher using it compresses `catalog.json`; stop publishing `catalog.json.z`.
An old catalog's `"compression"` key on a data track lands in the entry's `extra`, and its frames are still app-level DEFLATE nothing here inflates.

### The catalog track is timed and compressed ([#7729](https://github.com/moq-dev/moq/pull/7729), [#8907](https://github.com/moq-dev/moq/pull/8907))

`Catalog::default_track_info()` declares a millisecond timescale, `container::MAX_AGE` (30 s), and `moq_net::track::Compression::Deflate` beside the catalog priority, where release set the priority alone.
A catalog frame's timestamp is when that catalog takes effect, on the broadcast clock. Relays keep the last 30 s of catalog groups; a zero-delay reader still sees only the newest.

### Codec parameters use full names ([#10686](https://github.com/moq-dev/moq/pull/10686))

`H264::inline` is `H264::in_band`, and `AV1::bitdepth` is `AV1::bit_depth`.
`AV1::tier: char` and `H265::tier_flag: bool` are `tier: catalog::Tier` (`Tier::Main` or `Tier::High`): replace `'M'` or `false` with `Tier::Main`, and `'H'` or `true` with `Tier::High`.
These structs' own serde field names follow their Rust names; the catalog carries them as codec strings, so the catalog JSON is unchanged.

### `Container` is `#[non_exhaustive]` and gains `Raw` and `Cts` ([#9553](https://github.com/moq-dev/moq/pull/9553), [#10313](https://github.com/moq-dev/moq/pull/10313))

`catalog::Container` has two new variants, `Raw` (`"raw"`) and `Cts` (`"cts"`), which used to parse as `Container::Unknown`, and is `#[non_exhaustive]`: add a wildcard arm (`_ =>`) to each exhaustive `match`. A wildcard arm that needs the kind can match the named variants and read `Container::Unknown`'s `UnknownContainer::kind()`.

### The async API is opt-in

Enable the `async` Cargo feature to keep awaiting `catalog::Consumer::next` and `Catalog::subscribe`:
`hang = { version = "...", features = ["async"] }`. This also applies with `default-features = false`.
The feature is off by default; `catalog::Consumer::poll_next` stays available without it.
The generated `next` no longer requires `Catalog<E>: Unpin`.

### One `enabled` flag replaces `stalled` ([#4915](https://github.com/moq-dev/moq/pull/4915))

`VideoConfig::stalled: Option<bool>` is `enabled: bool`, with the meaning inverted, and `AudioConfig` gains `enabled`.
The `catalog::stalled` module is gone, and `Video::ranked()` puts disabled renditions last.
`stalled` is no longer written and is ignored on read.
Set `enabled = false` where you set `stalled = Some(true)`.

### Priorities are signed ([#6142](https://github.com/moq-dev/moq/pull/6142))

`catalog::Priorities` fields and `container::track_info`'s priority are `i8`, higher first, with 0 unset.
`PRIORITY` keeps its values (100, 90, 80, 60), which now sit above the unset default instead of below it, so their moq-lite bytes move from 100..60 to 228..188.

### `moq_net::Path` has no lifetime

The `broadcast` field of every rendition and data track config is `Option<moq_net::path::Relative>` instead of `Option<moq_net::path::RelativeOwned>`: replace `RelativeOwned` with `Relative`. See moq-net's migration for the rest.

### The catalog root carries a reader `version` ([#5806](https://github.com/moq-dev/moq/pull/5806))

`version` is reserved at the catalog root: decoding refuses a catalog newer than this crate reads with `Error::UnsupportedVersion`.
Serializing fails if the extension `E` has a member named `version` or any base section (`video`, `audio`, `sync`, `text`, `json`, `binary`, `stats`, `echo`, `include`).
Rename that member, such as `version` to `app_version`.

### `Catalog::media` is `without_ext` ([#8088](https://github.com/moq-dev/moq/pull/8088), [#9361](https://github.com/moq-dev/moq/pull/9361))

`Catalog::media()` is `Catalog::without_ext()`, which copies every section but `ext`. Where `media()` dropped `json` and `binary`, `without_ext()` keeps them; clear them yourself if you relied on that.

### Catalog wall times are `kio::clock::Wall` ([#6298](https://github.com/moq-dev/moq/pull/6298), [#7027](https://github.com/moq-dev/moq/pull/7027), [#9770](https://github.com/moq-dev/moq/pull/9770), [#9924](https://github.com/moq-dev/moq/pull/9924))

`catalog::Clock::wall_clock` returns `kio::clock::Wall` instead of `std::time::SystemTime`. Convert with `SystemTime::from(wall)` at a third-party boundary.
The `Clock::wall` field is a method: read `clock.wall()`.
`Clock::new` refuses an unscaled `moq_net::Timestamp` with `Error::TimestampOverflow`.

### hang errors drop dead variants ([#9361](https://github.com/moq-dev/moq/pull/9361), [#10686](https://github.com/moq-dev/moq/pull/10686))

`hang::Error` loses `Hex`, `MissingKeyframe`, `TimestampBackwards`, `Url`, `EmptyGroup`, `UnknownFormat`, and `ExpectedInt`, none of which was returned, and no longer converts from `hex::FromHexError`, `url::ParseError`, or `std::num::ParseIntError`.
Delete matches on them, and map those errors yourself where `?` converted them into `hang::Error`.
`TooManyRenditions` is gone too; see the rendition cap entry below.

### A lost catalog track is `Error::Moq` ([#6114](https://github.com/moq-dev/moq/pull/6114))

`catalog::Consumer::next` and `poll_next` return `Error::Moq` when the catalog track fails, instead of flattening it into `Error::Json`.
Match `Error::Moq` to tell a lost source from a malformed catalog.

### `Catalog` parses through `FromStr` ([#6471](https://github.com/moq-dev/moq/pull/6471), [#10686](https://github.com/moq-dev/moq/pull/10686))

The inherent `Catalog::from_str` is replaced by `impl FromStr for Catalog`, with the same `Error`.
Call `json.parse::<Catalog>()`, or bring `std::str::FromStr` into scope to keep calling `Catalog::from_str`.
`FromStr` for `Mode`, `TextFormat`, and `TextRole` can't fail: its `Err` is `std::convert::Infallible` instead of `Error`.

### The catalog rendition cap is removed

`catalog::MAX_RENDITIONS` and `Error::TooManyRenditions` are gone: a catalog with any number of renditions is accepted.
Delete matches on `TooManyRenditions`. An application that wants a limit counts `video.renditions`, `audio.renditions`, and `text.renditions` itself.

### Section decoding helpers are private ([#6517](https://github.com/moq-dev/moq/pull/6517))

`catalog::Section` and `catalog::deserialize_section` are gone from the public API. An application section decodes through its own serde impl; copy the fallback (an absent or non-object section reads as `Default`) if it needs one.

### Re-exports and helpers removed ([#8247](https://github.com/moq-dev/moq/pull/8247), [#8461](https://github.com/moq-dev/moq/pull/8461))

`hang::moq_net` is removed: depend on `moq-net` yourself.
`Catalog::to_json_pretty` is removed: call `serde_json::to_string_pretty(&catalog)`.

### Zero `jitter` and MP2 kind ([#10686](https://github.com/moq-dev/moq/pull/10686))

A rendition's `jitter` follows the `delay` rule: `Some(Duration::ZERO)` serializes by omitting the field, where it used to fail serialization, and reads back as `None`.
`AudioCodec::Mp2.kind()` returns the new `AudioCodecKind::Mp2` instead of `AudioCodecKind::Unknown`.

## 0.20 -> 0.21

### The catalog's `timeline` entry is `archive`

The root catalog's `timeline` is `archive` (`catalog::Archive`), and wall time moved to the root `clock: { wall, timescale }`.
An old publisher's catalog has no `archive`, so upgrade publishers before readers that need it.
Read wall time from `catalog.clock` instead of `catalog.timeline`.
