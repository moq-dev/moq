# Migrating moq-mux

How to adopt new APIs and update for breaking changes, newest first.

## 0.22 -> 0.23

### Finished tracks use `Hold` for ownership

Finishing now consumes the importer or producer and transfers ownership explicitly. Keep the
`catalog::Producer` alive for the catalog history that serves finished renditions. A rendition
with a known end is owned by that history and is evicted there. A track the catalog does not retain
is returned in a `moq_mux::Hold`: one without a usable end, or one whose catalog closed or whose
rendition was removed.

`import::{Track, TrackStream}::finish`, the codec importer finishes, and the `mp4`, `mkv`, and
`flv` import finishes return `Result<Option<Hold>>`. Keep every returned `Hold` for as long as its
tracks should remain available. The audio and video encoder finishes use the same return
type. Metadata-bearing finishes return their existing `Finished` struct with a public
`hold: Option<Hold>` field. This includes `container::Producer`, fMP4, MPEG-TS, and
`import::Demuxer`.

Read the track name and demand before finishing when the caller needs those values. Dropping a
`Hold` releases only the tracks it owns, and dropping the catalog producer releases the catalog
history.

### `import::Track::finish` takes an end ([#15079](https://github.com/moq-dev/moq/pull/15079))

`import::Track::finish(end)` takes an `impl Into<Option<Timestamp>>`: the exclusive end of the media, or `None` as before. `container::Producer` and the codec importers keep `finish()` and gain `finish_at(end)`. An end the media already reaches past is `InvalidEnd`.

### Container formats are Cargo features ([#15012](https://github.com/moq-dev/moq/pull/15012))

`container::flv`, `mkv`, `ts`, and `fmp4`, `isobmff`, and `mp4` are behind the `flv`, `mkv`, `ts`, and `mp4` features, and TTML text renditions behind `xml`, which `mp4` enables. All are on by default, so only a dependency with `default-features = false` changes: name the formats you use.

```toml
moq-mux = { version = "0.23", default-features = false, features = ["flv"] }
```

Enable `mp4` to read CMAF tracks, as a player does. Without it `catalog::hang::Wire` refuses a CMAF rendition with `Error::FeatureDisabled("mp4")`. `import::Demuxer::new` refuses a disabled `ContainerFormat` the same way, and `Error::{Cmaf, Flv, Mkv, Ts}` exist only with their formats.

FLV and MPEG-TS exports refuse CMAF renditions with or without `mp4`, so `moq-rtmp` enables only `flv` and `moq-srt` only `ts`.

### A refused timestamp is `Error::Moq(moq_net::Error::Timestamp(_))` ([#14799](https://github.com/moq-dev/moq/pull/14799))

Match it where you matched `Error::Moq(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))` on a write, or on `json_snapshot` and `json_stream` over an untimed track. A read of a peer's bad frame keeps the old error.
A raw container refuses a frame whose `decode` differs from its `timestamp` with `Error::UnsupportedContainer`.

### fMP4 parts are cut at fixed times ([#14725](https://github.com/moq-dev/moq/pull/14725))

`fmp4::Muxer::parts(segment, step)` is `parts(segment, start, step)`, and `fmp4::Parts::finish(end)` is `finish(duration, end)`: pass where the segment starts and how long it is listed. A part now holds the frames arriving in one `step` counted from `start`, instead of a `step` of decode time, so a `step` no frame arrives in cuts no part.

## 0.10 -> 0.22

### Container reads yield `container::Read` ([#5288](https://github.com/moq-dev/moq/pull/5288), [#10084](https://github.com/moq-dev/moq/pull/10084))

`container::Consumer::read` and `poll_read` yield `container::Read` instead of `Frame`: `Read::Frame { group, frame }`, `Read::Gap { timestamp, duration }` where media was lost, and `Read::End { group, end }` where the publisher declared its media stops. `Consumer::discontinuity()` and `Consumer::end()` are removed; reset decoders on `Read::Gap` and handle the end on `Read::End`. No gap precedes the first item.
`Read` and its variants are `#[non_exhaustive]`: match with a wildcard arm and `..` in each variant pattern. `Gap::duration` is a `std::time::Duration`.

```rust
// Before
while let Some(frame) = consumer.read().await? {
	decode(frame);
}
// After
while let Some(read) = consumer.read().await? {
	match read {
		container::Read::Frame { frame, .. } => decode(frame),
		container::Read::Gap { .. } => reset(),
		_ => {}
	}
}
```

### A container decode error ends the reader ([#5942](https://github.com/moq-dev/moq/pull/5942))

A payload that fails to decode ends `container::Consumer` with that error instead of reading as a gap. Only a transport abort or an evicted group reads as `Read::Gap`. Rebuild the consumer to continue.

### A `Delay` sets where a consumer starts ([#7311](https://github.com/moq-dev/moq/pull/7311), [#7597](https://github.com/moq-dev/moq/pull/7597))

`container::Consumer::set_max_age(Duration)` is `set_delay(container::Delay)`.
`Delay { min, max }` defaults to `min: None`, `max: Some(0)`. `max` (`None` for no limit) is the staleness `set_max_age` took, and the consumer skips a missing group once it is that late. `min` is the playout delay: an unfloored consumer starts at the group covering the live edge less `min`.
Subscribe with `delay.subscription(subscription)` so the publisher keeps what the consumer will wait for.
Replace `consumer.set_max_age(d)` with `consumer.set_delay(Delay::default().with_max(d))`, and set `min` to your playout delay.

### `container::Playout` carries the audio warmup ([#7864](https://github.com/moq-dev/moq/pull/7864))

Build an audio consumer from the catalog rendition's `warmup` with `container::Playout::new(delay, warmup)`: subscribe with `playout.subscription(subscription)`, which widens the max delay by the warmup, and build the consumer with `playout.consumer(track, format)`. A rendition without a warmup uses `Consumer::new(track, format)` and `set_delay(delay)`.

### The catalog consumer is opaque ([#5630](https://github.com/moq-dev/moq/pull/5630), [#9875](https://github.com/moq-dev/moq/pull/9875), [#10686](https://github.com/moq-dev/moq/pull/10686))

Construct `catalog::Consumer` with `Consumer::new(&broadcast, format).await`, poll a `catalog::Subscribing` from code that can't await, or read a hang catalog track you already hold with `Consumer::hang(track)`; `catalog::Producer::consume` returns one too. Read it through `catalog::Stream` (`use moq_mux::catalog::Stream as _;`).
`catalog::hang::Consumer`, `catalog::msf::Consumer`, and `catalog::Consumer`'s `Hang` and `Msf` variants are private.
`catalog::Stream::next` and `poll_next` (and so `catalog::Consumer` and `catalog::Select`) yield `moq_json::Timed<Catalog<E>>` instead of `Catalog<E>`: read `.value` for the catalog and `.at` for when it takes effect. A custom `impl Stream` returns `moq_json::Timed::new(catalog, at)`.

### Catalog edits take the timestamp they take effect at ([#9281](https://github.com/moq-dev/moq/pull/9281), [#10686](https://github.com/moq-dev/moq/pull/10686))

`catalog::Producer::modify()` is `modify(timestamp)`, and `mutate(f)` is `mutate(f, timestamp)`, where `timestamp` is `impl Into<Option<moq_net::Timestamp>>`.
Pass the timestamp of the frame the change takes effect at, or `None` for a change no frame times, which is stamped under the lock as the old call was.
A timestamp that doesn't pass the last published catalog fails with `Error::TimestampRewind` instead of being bumped; batch the edits at one frame into one guard.

### `catalog::hang::Container` is the opaque `catalog::hang::Wire` ([#9553](https://github.com/moq-dev/moq/pull/9553), [#9875](https://github.com/moq-dev/moq/pull/9875), [#9923](https://github.com/moq-dev/moq/pull/9923))

The `Container` enum (`Legacy`, `Cmaf`, `Loc`) is the opaque `catalog::hang::Wire`. Construct it with `Wire::legacy(kind)`, `Wire::loc(kind)`, `Wire::raw(kind)`, `Wire::cts(kind)`, or `Wire::cmaf(fmp4_wire)`, or `Wire::try_from(&config)` for a `VideoConfig`/`AudioConfig`; it can't be matched, so call the `container::Container` methods on it.

### A decoder identity change publishes a new track ([#7110](https://github.com/moq-dev/moq/pull/7110), [#10665](https://github.com/moq-dev/moq/pull/10665))

A rendition never changes its identity in place: `codec`, `description`, `container`, `display_aspect_width`/`display_aspect_height`, and `interlaced` for video, `codec`, `description`, `container`, `sample_rate`, and `channel_count` for audio, and `format` and `container` for text (see `hang::catalog::VideoConfig::same_identity`).
`container::Producer::set` and `modify` (at `Guard::commit`) refuse such a change with `Error::IdentityChanged`; every other field still updates in place.
The codec importers (H.264, H.265, AV1, VP8, VP9) publish a stream whose identity changes, such as a new SPS profile or level, or a new avcC, under the next free `<name>/<n>` and finish the old track.
TS AAC, MP2, AC-3, and E-AC-3, and FLV in-band audio start a new track when a frame header changes the format instead of ignoring it.
Read `name()`, `demand()`, and `track()` from the importer after each write rather than caching them.
An av1C without a sequence header in its `configOBUs` no longer publishes a rendition: the stream's first sequence header does.

### A custom rendition type implements `catalog::Published` ([#10686](https://github.com/moq-dev/moq/pull/10686))

`container::Producer::{set, set_bitrate, modify, timestamp}` exist only for a published rendition type. A custom `RenditionConfig<E>` needs `impl catalog::Published for X {}`.

### Selection never holds a disabled rendition ([#7942](https://github.com/moq-dev/moq/pull/7942))

`select::Broadcast::retain` and `catalog::Select` never select a rendition the catalog marks `enabled: false`, and drop one already selected on the snapshot that disables it. No API change.

### `catalog::Config::with_max_age(None)` is unlimited ([#7729](https://github.com/moq-dev/moq/pull/7729))

`Config::with_max_age` no longer treats `None` as "keep hang's default": an unset `Config` mints media tracks with `hang::container::MAX_AGE` (30 s), as before, `None` sets no publisher limit, and a value is that value.
Callers that passed an optional override straight through call `with_max_age` only when it is set.

```rust
// Before
Config::default().with_max_age(override_or_none);
// After
let mut config = Config::default();
if let Some(max_age) = override_or_none {
	config = config.with_max_age(max_age);
}
```

The catalog track takes the same max age as the media tracks (30 s unless set).

### The join interval replaces timelines

The `timeline` module is gone, along with `catalog::Config::with_timeline`, `catalog::Producer::timeline()`, `container::Producer::with_recorder`, `DEFAULT_DURATION_MIN`, and `Error::{TimelineOverrun, TimelineDeferredPending, TimelineDeferredRecord, InvalidTimescale}`.
Every video and audio track joins the broadcast's `sync.interval`, declared once with the largest of their intervals: `catalog::Reserved::with_interval` (the track's longest group, its GOP) or, without one, the longest group measured over the track's first second or group, whichever is longer. A catalog seeded or modified with its own `sync.interval` keeps it.
The broadcast clock is advertised as `sync.clock` rather than a root `clock`.
`container::fmp4::Muxer::fragment` takes a third argument, where the content ends, which times the last sample when neither its codec nor a duration marker does; pass `None` to keep the old behavior.

### Compression moves to the track

`catalog.json.z` is gone: `catalog::Producer` publishes one `catalog.json` with `Compression::Deflate` (the MSF `catalog` stays uncompressed).
`CatalogFormat::HangZ` and `catalog::hang::Consumer::compressed` are removed; read `CatalogFormat::Hang` with `catalog::Consumer::new`, which reads a compressed track like a plain one.
`json::Config::compression` and `with_compression` are removed: create the track with `moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate)` instead. `Error::UnsupportedCompression` and `Error::Binary` are gone with them.
The `binary` module and `catalog::Producer::binary_snapshot` and `binary_stream` are deleted, along with the moq-binary dependency: publish opaque bytes on a plain track, or JSON through `json_snapshot` and `json_stream`. moq-binary is retired ([moq-net's guide](../moq-net/MIGRATE.md#retired-packages)).

### `catalog::Producer::new` returns `moq_mux::Error`

`catalog::Producer::new` returns `moq_mux::Result<Self>` instead of `Result<Self, moq_net::Error>`. `?` into `anyhow` is unchanged; a `moq_net::Error` arrives as `Error::Moq`.

### `VideoHint::to_config` is private ([#8298](https://github.com/moq-dev/moq/pull/8298))

`catalog::VideoHint::to_config` is crate-private: pass the hint to `catalog::Reserved` and let the importer build the config. `catalog::Estimator` is private too: let a catalog-created producer measure.

### Reserved sections are a `hang` error ([#9924](https://github.com/moq-dev/moq/pull/9924))

`Error::ReservedSection` is removed: `Extra::set` and `Guard::set_section` return `Error::Hang(hang::Error::ReservedSection(_))`.

### Finishing a producer or importer returns a `Finished` handle ([#8395](https://github.com/moq-dev/moq/pull/8395), [#8946](https://github.com/moq-dev/moq/pull/8946))

`finish(&mut self)` is `finish(self)`, returning a handle to hold for as long as the track should stay published (dropping it releases the track and its rendition):

| Before | After |
| --- | --- |
| `container::Producer::finish(&mut self) -> Result<()>` | `finish(self) -> Result<container::Finished<C, R>>` |
| `codec::{aac, av1, flac, h264, h265, mp3, opus, vp8, vp9}::Import::finish(&mut self)` and `codec::legacy::Import::finish` | `finish(self) -> Result<container::Finished<..>>` |
| `import::{Track, TrackStream}::finish(&mut self)` | `finish(self) -> Result<import::track::Finished>` |
| `container::{mkv, fmp4, flv}::Import::finish(&mut self) -> Result<()>` | `finish(self) -> Result<{mkv, fmp4, flv}::Finished<E>>` |
| `container::ts::Import::finish(&mut self) -> anyhow::Result<()>` | `finish(self) -> Result<ts::Finished<E>>` |
| `container::ts::Programs::finish(&mut self) -> anyhow::Result<()>` | `finish(self) -> Result<ts::programs::Finished>` |
| `import::Container::finish(&mut self) -> Result<()>` | `import::Demuxer::finish(self) -> Result<import::container::Finished<E>>` |

`ts::programs`, `ts::passthrough`, `import::container`, and `import::track` are public modules, to name their `Finished`.
Bind the result, `let finished = producer.finish()?;`, and hold it where you held the producer. A caller that finished through `&mut` (a field) moves the producer out (`Option::take`, destructuring) and stores the `Finished` instead.
Hand `ts::programs::Finished`'s broadcasts, with the handle that owns their tracks, to `moq_mux::Linger` to keep the finished programs up for a fixed time:

```rust
let finished = programs.finish()?;
moq_mux::Linger::new(finished.broadcasts(), finished, moq_mux::Linger::DEFAULT).wait().await;
```

### `abort(err)` is removed ([#10616](https://github.com/moq-dev/moq/pull/10616))

The importers' (`codec::*::Import`, `codec::legacy::Import`, `container::{mkv, fmp4, flv, ts}::Import`, `ts::Programs`, `import::{Track, TrackStream, Demuxer}`), `container::Producer`'s, and the `Finished` handles' `abort(err)` are removed: drop the producer or importer instead. Its tracks end unfinished, and no error code reaches readers.
Dropping an importer leaves its tracks unfinished: call `finish()` to end them cleanly.

### Importers keep the source's timestamps

`clock::Anchor`, `clock::Lane`, `SourceMap`, `Clock::source`, the importers' `live()`, and `ts::Programs::live()` are gone; delete the `live()` calls. The `clock` module is private: name `moq_mux::Clock`.
Importers publish the source's own timestamps and anchor the catalog clock on their first frame.
An importer whose first frame arrives once the clock is in use (taken with `catalog.clock()`, published, or pinned with `Config::with_clock`) shifts its timestamps onto it, so its first frame lands at now.
Importers sharing a timestamp base reserve with `catalog.reserve()` and share one `catalog::Timebase` through `with_timebase`. A container import takes it through `ContainerInit::with_timebase`; `ContainerInit` is generic over the catalog extension (`ContainerInit<E>`) and no longer derives `PartialEq`.

### Importers refuse a timestamp rewind

A backward timestamp is an encoder restart and needs a new broadcast.
Every importer, MPEG-TS included, now ends with `TimestampRewind` on a loop wrap, restart, or join below the edge instead of shifting past it.
`container::Producer` refuses a group that does not start strictly after the previous group's start, or a frame below the start of the group before its own.
A keyframe below the current group's frames continues that group instead of opening a new one, and frames that would present behind a later group are dropped and counted. A passthrough TS import splices a PCR step behind a discontinuity marker instead of ending.
`container::TimestampRewind` is a struct with public `timestamp` and `floor` fields, both `moq_net::Timestamp`, instead of a unit struct ([#4725](https://github.com/moq-dev/moq/pull/4725)).

### Importers publish the catalog at their first frame

The fMP4, MKV, and MPEG-TS importers hold the catalog until the first frame of a selected track, as FLV already did, so the first snapshot carries the final `sync.clock`.
A track deselected by `with_select` does not release it.
A `moov` or `Tracks` decoded after `finish()` is refused with `fmp4::Error::MoovAfterFinish` or `mkv::Error::TracksAfterFinish`.

### `container::Frame` is built with `Frame::new` ([#9794](https://github.com/moq-dev/moq/pull/9794), [#10686](https://github.com/moq-dev/moq/pull/10686))

`container::Frame` is `#[non_exhaustive]` and gains `decode: Option<Timestamp>`, a decode time an importer may set. Replace a struct literal with `Frame::new(timestamp, payload)`, then `.with_keyframe(..)`, `.with_decode(..)`, and `.with_duration(..)`.
The `Container` trait gains `decode_order()`, which defaults to `false`.

### `Container` decodes one frame instead of reading a group

`Container::poll_read(group, waiter)` and its async `read(group)` are replaced by `Container::decode(frame)`, which decodes one `moq_net::frame::Frame` into media frames.
Read the frame yourself and hand it over: `while let Some(frame) = group.read_frame().await? { for media in container.decode(frame)? { .. } }`.
An implementation drops its `group.poll_read_frame` call and its `None` end-of-group case, and decodes the frame it is given.
`Container::write` takes `&mut container::Writer` instead of `&mut moq_net::group::Producer`: write each object with `group.write_frame(timestamp, payload)`, and the first frame creates the group.

### Groups are named by their start ([#8638](https://github.com/moq-dev/moq/pull/8638), [#9848](https://github.com/moq-dev/moq/pull/9848))

`GroupConsumer::sequence()` is `start()`, and the `group` fields of reads carry group starts, in the track's timescale, instead of sequence numbers.
Every importer's and producer's `seek(sequence)` is removed: write the next frame at its timestamp, and a group starts there.

### Reorder delays are `Duration`s ([#9923](https://github.com/moq-dev/moq/pull/9923))

`container::Producer::reorder(Timestamp)` and the H.264 and H.265 importers' `observe_reorder(Timestamp)` take a `std::time::Duration`: convert with `Duration::try_from(timestamp)?`.

### `flush` is removed ([#6595](https://github.com/moq-dev/moq/pull/6595))

`catalog::Estimator::flush`, `container::Producer::flush`, `import::Track::flush`, and every codec importer's `flush` are removed, since nothing reads the wall clock any more: delete the calls.
`delay` is measured from the order of the timestamps you write, so importers advertise it too, and `jitter` covers only reorder delay and batch spans.

### H.264 and H.265 importers declare `reorder` ([#6453](https://github.com/moq-dev/moq/pull/6453))

The H.264 and H.265 importers declare the catalog's video `reorder` from the SPS and keep the first declaration for the track; a later SPS that reorders deeper fails the import.
For a rendition that declares `reorder`, the MPEG-TS, Matroska, and FLV exports derive each group's decode times from that group's frames alone, ignoring `jitter` and `framerate`. A frame reordered deeper than declared, or a `reorder` the codec level cannot reach, ends the export. Correct the source, or leave `reorder` unset to keep inferring decode times from timestamps.

### fMP4 import unwraps to Legacy ([#6250](https://github.com/moq-dev/moq/pull/6250))

`container::fmp4::Import` now publishes one `Legacy` frame per sample instead of one `Cmaf` frame per fragment.
Call `.with_cmaf(true)` to keep publishing CMAF. `"cmaf"` still parses as `import::ContainerFormat::Fmp4`, which now unwraps.

### fMP4 decode errors are terminal

After `container::fmp4::Import::decode` fails, later decodes, cuts, seeks and discontinuities return that error without reading input or changing tracks, including through `import::Demuxer`.
Replace the importer to resume instead of feeding it another box or segment. `finish()` still ends the tracks with the accepted media and does not reset the error.
HLS replaces a refused importer immediately; transient fetch failures still keep their retry budget.

### Container imports go through `import::Demuxer` ([#6449](https://github.com/moq-dev/moq/pull/6449), [#9923](https://github.com/moq-dev/moq/pull/9923), [#10686](https://github.com/moq-dev/moq/pull/10686))

`import::Container` is `import::Demuxer`, which needs only `E: CatalogExt`, and `import::ContainerStream` is gone: build `import::Demuxer::new(broadcast, reserved, &ContainerInit::new(format, Bytes::new()))` and push every byte through `decode`. `Demuxer::cut` returns a `Result`. The `"m2ts"` alias no longer parses.
A TS import records the `mpegts` section (verbatim PIDs such as SCTE-35 cues) only when the init opts in with `ContainerInit::with_mpegts()`, for an extension implementing `ts::Catalog`.
`import::TrackStream::video` takes a `VideoInit<StreamFormat>` (`H264`, `H265`, or `Av01`): convert with `VideoInit::try_into()`, which refuses a format that isn't self-describing.

### The Annex B import formats are named `h264` and `h265` ([#9129](https://github.com/moq-dev/moq/pull/9129))

`import::VideoFormat::Avc3` is `H264`, and `Hev1` is `H265`. The format strings `"avc3"` and `"hev1"` no longer parse: use `"h264"`, and `"h265"` or `"hevc"`.

### MKV and FLV import refuse malformed tracks and unsupported codecs ([#6908](https://github.com/moq-dev/moq/pull/6908), [#7234](https://github.com/moq-dev/moq/pull/7234))

MKV import fails on a malformed track, a duplicate or zero `TrackNumber`, a zero `TimestampScale`, a block timestamp outside the `u64` timeline, an unsupported codec or subtitle encoding, or input truncated at `finish()`, instead of skipping the track or wrapping the timestamp. Input after `finish()` fails with `mkv::Error::TracksAfterFinish`.
MKV import also refuses subtitle tracks (which used to become WebVTT text renditions), CMAF output, and video `BlockGroup`s with fields after their `Block`: remux video as `SimpleBlock`s, extract subtitles separately, and select Legacy or LOC. Truncation reports `mkv::Error::Truncated` instead of `MatroskaParse`, and `mkv::Error` drops `InvalidSubtitle`.
FLV import fails with `Error::UnknownFormat` on an unsupported legacy or enhanced codec instead of dropping its tags.
Supply valid metadata and supported codecs, or transcode or remove unsupported media tracks before import. Tracks of an unsupported role (such as MKV buttons) are still skipped.

### TS import returns `ts::Error` ([#8939](https://github.com/moq-dev/moq/pull/8939))

`ts::Import::decode`, `ts::Programs`, and the TS exports return `ts::Error` (inside `moq_mux::Error::Ts`) instead of `anyhow::Error`. `Error::Other` and `From<anyhow::Error> for Error` are removed. `?` into `anyhow` still works.

### TS video assembles across PES boundaries ([#6534](https://github.com/moq-dev/moq/pull/6534))

TS import emits one frame per access unit with its source presentation time, and fails on missing timing instead of repeating a timestamp.
Several access units in one PES need anchored POC plus declared proportional timing: AVC's TS timing descriptor needs both `fixed_frame_rate_flag` and `temporal_poc_flag` alongside fixed-rate SPS VUI, and HEVC needs VUI's `vui_poc_proportional_to_timing_flag`. Configure the encoder or muxer to declare that clock, or supply each access unit's PTS in its own PES. Call `finish()` to drain a clean tail.

### TS service information expires on the program clock

TS import retracts SI sub-tables and incomplete generations that stop repeating within their table's maximum interval (30 seconds for unknown tables).
Repeat current tables within that interval; stale tables no longer remain advertised indefinitely.
Host time and stalled PCR do not age SI, and existing readers can finish snapshots they already hold.

### TS sections use PCR placement

A `verbatim` section frame's timestamp is the program clock at its first section byte, derived from the PCR, rather than the latest video PTS.
Stamp hand-built section frames with their arrival on that clock, as for `pesPacket`; import existing recordings from their source again to recover the placement.
A PMT naming no PCR PID refuses section streams; a later PMT naming one restores their routing. Sections before the first PCR or past a lone PCR are dropped and counted as `unplaced`, as whole PES are.
SCTE-35 splice times still absorb the media's offset through `pts_adjustment`; the frame timestamp does not name the splice time.

### TS private PES rides `pesPacket` tracks; `verbatim` is sections only ([#5921](https://github.com/moq-dev/moq/pull/5921))

`ts::Framing::Pes` and `ts::Verbatim::stream_id` are gone, and `Verbatim::framing` no longer defaults: a catalog naming `"framing": "pes"`, or a `verbatim` record without `framing`, fails to parse.
`ts::Import` now publishes every undecoded PES stream as a `ts::PesPacket` track, each frame one whole PES packet placed by the PCR.
Write a hand-built PES track as `Track { pes_packet: Some(PesPacket::new(stream_type)), .. }` with each frame the whole PES, and a `verbatim` one only for sections, with `Framing::Section`.
Recordings published with `pes` framing no longer export; import their source again.

### Repeated MSF track names and PMT PIDs keep the last entry

An MSF catalog naming a track twice keeps the later track as that rendition, and a hang catalog projected to MSF advertises one track per namespace and name, the later rendition's.
A TS PMT listing a PID twice routes it by the later entry instead of failing the import.

### Passthrough fMP4 refuses a rewound group as `TimestampRewind` ([#6426](https://github.com/moq-dev/moq/pull/6426))

A passthrough `container::fmp4::Import` refuses a group that starts below the previous one with `Error::TimestampRewind` before opening it, as an unwrapped track does, instead of `Error::Moq(moq_net::Error::TimestampMismatch)` from a group it already opened.
Match `TimestampRewind` where you matched `TimestampMismatch`.

### Video importers drop `tick`, `idle`, and `observe_lag` ([#4915](https://github.com/moq-dev/moq/pull/4915))

The H.264, H.265, AV1, VP8, and VP9 `Import`s no longer take liveness hints; a stalled rendition is marked by the catalog's `enabled` flag instead.
Delete the calls.

### AAC configs are built with `Config::new` ([#4973](https://github.com/moq-dev/moq/pull/4973), [#8298](https://github.com/moq-dev/moq/pull/8298))

`codec::aac::Config { .. }` literals become `Config::new(profile, sample_rate, channel_count)`.
`aac::Config::encode` returns a `Result` and fails with `UnsupportedChannelCount` for a count no `channelConfiguration` names, instead of writing stereo.
`From<aac::Config> for hang::catalog::AudioConfig` is `TryFrom`, so convert with `try_into()?`.

### The Opus mapping family lives only on `mapping` ([#4851](https://github.com/moq-dev/moq/pull/4851))

`codec::opus::Config::mapping_family` is gone; drop the field.
Family 0 is `mapping: None`; any other family is `mapping.family()`.

### Codec internals are private ([#10686](https://github.com/moq-dev/moq/pull/10686))

`codec::flac::{Import, Config}`, `codec::annexb::{START_CODE, after_start_code}`, and `codec::h264::Sps` are private, and `codec::annexb::length_prefixed_to_annexb` is deleted.

### `Source` is built from the resolved broadcast ([#5252](https://github.com/moq-dev/moq/pull/5252))

`Source::new(origin, path)` is `Source::new(origin, broadcast)`: resolve the broadcast first, and catalog references resolve from its path.
`Source::broadcast()` returns it without awaiting.
Every later request for a path, siblings included, stays on the broadcast first held there and fails once it ends, so build a new `Source` to follow a new instance.

```rust
let broadcast = origin.request(path, None).await?;
let source = Source::new(origin, broadcast);
```

### `Source` waits for a sibling's first announcement ([#6254](https://github.com/moq-dev/moq/pull/6254))

`Source::bind`, `resolve`, and `subscribe_track` now wait for a sibling nothing announces yet instead of failing with `Unroutable`, and keep the first identity they resolve: once it goes, they answer that ended broadcast rather than waiting for the next.
Where you skipped a rendition on that error, bound the call yourself (`tokio::time::timeout`, or drop it), or follow the sibling's identities with `Source::follow`.

### `moq_net::Path` has no lifetime

`Source::resolve_reference` takes `Option<&Relative>` and returns `Option<Path>`, and `ts::Programs::new` takes `impl Into<moq_net::Path>`, so pass a `Path`. Replace `PathOwned` with `Path` and drop `to_owned()` and `into_owned()` on paths. See moq-net's migration for the rest.

### TS export follows its catalog stream ([#5147](https://github.com/moq-dev/moq/pull/5147), [#7981](https://github.com/moq-dev/moq/pull/7981))

`ts::Export<E>` is `ts::Export<S: catalog::Stream>`. `ts::Export::new(source).await` is synchronous `ts::Export::new(source, catalog, delay)`: subscribe with `source.catalog::<ts::Ext>(format).await?` to keep MPEG-TS metadata, or `()` for media only, select renditions on the stream before passing it in, and pass the delay `with_max_age` took (the CLI uses 1 s).
`with_ts`, `with_catalog_format`, and `with_max_age` are removed. `resume` is `follow(broadcast, catalog) -> Result<Self>`, synchronous, and `Source::returned` is gone. `ts::Follower` follows a path's identities the way `moq export ts` does.
`ts::Release::new(source, format, delay)` takes its delay the same way. The delay is fixed after construction.

### The export delay is `with_delay` ([#4645](https://github.com/moq-dev/moq/pull/4645), [#8298](https://github.com/moq-dev/moq/pull/8298))

The fMP4, MKV, FLV, H.264, and H.265 exports' `with_max_age(d)` is `with_delay(container::Delay::default().with_max(d))`. MKV and FLV write each frame `min` after its decode time, on a clock that follows the source's; fMP4 starts `min` behind the live edge. `ts::Export` takes its delay as the third `new` argument.
`ts::stats::Export` is no longer `Eq`.

### FLV export takes a catalog stream ([#4987](https://github.com/moq-dev/moq/pull/4987), [#8298](https://github.com/moq-dev/moq/pull/8298))

`flv::Export` is `flv::Export<S: catalog::Stream>`. `flv::Export::new` is synchronous and takes `(source, catalog)`, like `fmp4::Export` and `mkv::Export`.
`with_catalog_format` and `with_select` are gone: open the catalog yourself with `source.catalog(format).await?` and narrow it with `catalog::Stream::select`.
`flv::Export::poll_next` and `next` return `moq_mux::Result`: match `moq_mux::Error::Flv(flv::Error)`, or keep using `?` into `anyhow`. `Error::NegativeFlvPts` is `flv::Error::NegativePts` ([#10686](https://github.com/moq-dev/moq/pull/10686)).

### fMP4 export fixes its track set at the init segment

`fmp4::Error` drops `MissingVideoTrack`, `MissingAudioTrack`, and `NoCatalogSnapshot`, and adds `TrackAdded`, `TrackChanged`, `TrackRewound`, and `TrackUndescribed`.
`fmp4::Export` ends with one of these where it used to write a track missing from the moov, and a broadcast that ends with media queued behind an undescribed track is an error instead of `Ok(None)`.
Restart the export to pick up a new rendition.

### fMP4 export of Annex-B H.264 and H.265 starts from the catalog

When the catalog codec string and dimensions are enough, the export writes an `avc3` or `hev1` init before the first keyframe and leaves the parameter sets in the samples.
A keyframe whose parameter sets never appeared ends the export instead of waiting 30 seconds.

### CMAF timescales must match the init

CMAF `Wire::write` refuses a track whose timescale is not the init's `mdhd` timescale with `fmp4::Error::TimescaleMismatch`.
A track you create yourself declares it with `track::Info::with_timescale`, passed to `create_track`.

```rust
let info = track::Info::default().with_timescale(Timescale::new(mdhd_timescale)?);
let track = broadcast.create_track(name, info).context("a live track holds the name")?;
```

### `fmp4::Wire` is built from the init ([#8298](https://github.com/moq-dev/moq/pull/8298))

`container::fmp4::Wire::new(trak)` and `Wire::trak` are removed: build the wire with `Wire::from_init`, which refuses a handler that isn't audio or video.

### fMP4 helpers removed ([#8247](https://github.com/moq-dev/moq/pull/8247), [#8298](https://github.com/moq-dev/moq/pull/8298), [#8956](https://github.com/moq-dev/moq/pull/8956))

`container::fmp4::{Fragmenter, fragment}` and `Muxer::fragmenter` are removed: cut per-frame fragments with `Muxer::fragment` on one frame, or with `Export`. `Muxer::with_framerate` is removed.
`container::fmp4::mp4_atom` is removed: depend on `mp4-atom` directly.
`Error::Mp4` and `fmp4::Error::Mp4` hold an `Arc<dyn Error + Send + Sync>`. `fmp4::Error::UnknownCodec(String)`, `UnsupportedCodec(String)`, and `MetadataTooLarge { kind: String, .. }` carry the four-character code.

### TS stats live in `ts::stats` ([#4909](https://github.com/moq-dev/moq/pull/4909), [#5849](https://github.com/moq-dev/moq/pull/5849))

`ts::Stats` is `ts::stats::Snapshot`, and `ts::StreamStats` is `ts::stats::Stream`, whose `track` is an owned `String`.
`ts::Export::stats` returns `ts::stats::Export`, whose `dropped`, `trimmed`, `gaps`, `drift`, and `out_of_tolerance` live in its `release` field (`ts::stats::Release`); feed it to `ts::stats::Log` with `.into()`.
`ts::MultipleProgramsError` is the `ts::Error::MultiplePrograms` variant: match it instead of downcasting.

### JSON writes take a broadcast-clock timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691))

`json::Snapshot::update` and `json::Stream::append` take `(&value, timestamp)`, a required `moq_net::Timestamp` on the broadcast clock, instead of `impl Into<moq_net::Timed<&T, Instant>>`. Every track in a broadcast shares that clock's epoch, so nothing stamps a write for you.
Replace `update(&value)` and `update(Timed::from(&value).at(instant))` with `update(&value, at)`, taking `at` from `catalog.clock().now()` or `catalog.clock().capture(instant)?`.

`catalog::Producer::json_snapshot` and `json_stream` refuse a track without a timescale with `Error::Moq(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))`: create it with `moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)`.

### JSON consumers return `Timed<T>` ([#5677](https://github.com/moq-dev/moq/pull/5677), [#7736](https://github.com/moq-dev/moq/pull/7736))

`json::Consumer::next` / `poll_next` return `moq_json::Timed<T>` instead of `T`; read `.value`, and `.at`, the frame's `Timestamp` (the group key on a track without a timescale).
On a snapshot track `next` skips a state a newer one superseded before you read it (use a stream track for every record); call `latest` / `poll_latest` for the newest. `latest` on a stream track fails with `UnsupportedMode`.
`json::Consumer::from_track` takes a `moq_net::track::Consumer` instead of a `track::Subscriber` and is now `async`: a snapshot track's reader subscribes itself, and a stream track's subscription resolves before it returns. A refused snapshot subscription surfaces from the first read.

### JSON snapshot `delta_ratio` is `deltas`

`json::Config::delta_ratio` and `with_delta_ratio` are replaced by `json::Config::deltas` and `with_deltas` (default `true`). `catalog::Producer::json_snapshot(track, config)` takes no third argument. Call `json::Config::default().with_deltas(false)` where you called `with_delta_ratio(0)`. A custom catalog entry always publishes with deltas.
Snapshot groups roll on joiner demand: create the track with `track::Info::default().with_refresh(track::Refresh::default().with_ratio(n))` and drive `json::Snapshot::refresh` (or `poll_refresh`) beside your updates.

### `json::Snapshot` and `json::Stream` drop the catalog type ([#6398](https://github.com/moq-dev/moq/pull/6398))

`json::Snapshot<T, E>` and `json::Stream<T, E>` are `json::Snapshot<T>` and `json::Stream<T>`. Drop the second type argument; constructors are unchanged.

### The async API is opt-in

Enable the `async` Cargo feature to keep awaiting moq-mux:
`moq-mux = { version = "...", features = ["async"] }`. This also applies with `default-features = false`.
The feature is off by default, and every `poll_*` method stays available without it.
It covers the `next`, `read`, `latest`, `refresh`, `ready`, `wait`, and `broadcast` methods beside each poll:
`catalog::Stream::next`, the container `Consumer` and `GroupConsumer`,
every exporter (`next`, and fMP4's `next_chunk`), `ts::Follower`, `ts::Release`, `follow::Identities`,
`json::Consumer`, `json::Snapshot`, `rate::Grant`, `Binding`, and `Linger`.
It also covers the async functions with no poll of their own: `catalog::Consumer::new`,
`Source::{catalog, resolve, subscribe_track}`, `ts::Release::new`, `json::Consumer::from_track`, and the JSON catalog entry's `subscribe`.
`fmp4::Muxer::read` is async too; without the feature, drive `fmp4::Muxer::poll_read`, passing the same
empty `Vec` to every poll of one group.
moq-mux no longer enables `moq-json/async`: enable it yourself to await moq-json's readers directly.

### Rate following can disable a simulcast rung

`rate::Control::target` returns a `rate::Target` instead of a `Rate`, and `rate::Control::update` returns `Option<rate::Target>`: `Target::Enabled(rate)` is the bitrate to encode at, and `Target::Disabled` means stop encoding and advertise the rendition disabled.
`rate::Policy` gains `lower`, the next lower rendition's ceiling; a policy without it never yields `Target::Disabled`.
Match `Target::Enabled(rate)` where you took the rate before.

### `Clock` is not `Copy` and takes `Wall` ([#5429](https://github.com/moq-dev/moq/pull/5429), [#6298](https://github.com/moq-dev/moq/pull/6298), [#7218](https://github.com/moq-dev/moq/pull/7218))

`moq_mux::Clock` is `Clone`, not `Copy`: `.clone()` where you copied it. `Clock::at` takes a `kio::clock::Wall` instead of a `SystemTime`, and `Clock::wall_clock` returns a `Wall`.
`Clock::wall()` returns `Option<hang::catalog::Clock>` instead of panicking, so handle `None`. `Clock::wall_clock` and `Timebase::place` refuse a clock without one.

### Priorities are signed ([#6142](https://github.com/moq-dev/moq/pull/6142))

`track_info` on the catalog producer and tracks takes an `i8` priority, higher first, with 0 unset; pass `hang::catalog::PRIORITY` as before.

### Catalog read errors use `hang`'s variants ([#6114](https://github.com/moq-dev/moq/pull/6114))

The catalog consumer reports a lost catalog track as `Error::Moq` instead of `Error::Json(moq_json::Error::Net(_))`, and any other catalog decode failure (such as a bad DEFLATE stream) as `Error::Hang(hang::Error::Json(_))` instead of `Error::Json(_)`.
Match `Error::Moq` to detect a lost source.

### Removed error variants ([#9361](https://github.com/moq-dev/moq/pull/9361))

`Error::Url` is removed; nothing returned it.

### moq-loc is `container::loc` ([#9924](https://github.com/moq-dev/moq/pull/9924), [#10683](https://github.com/moq-dev/moq/pull/10683))

The moq-loc crate is folded into moq-mux and no longer published: `moq_loc::{encode, decode, Frame, Error}` are `moq_mux::container::loc::{encode, decode, Frame, Error}`, and `moq_mux::Error::Loc` wraps `container::loc::Error`.
`encode(timestamp, &payload)` is `encode(&Frame::new(timestamp, payload))`, and writes a 0x08 Timescale property before the timestamp when the frame's `timescale` is set.
`Frame` is `#[non_exhaustive]`: replace a `Frame { timestamp, payload, .. }` literal with `Frame::new(timestamp, payload)`, then set `frame.timescale` for a per-frame timescale.
`Frame::timescale` is `Option<moq_net::Timescale>` instead of `Option<u64>`: read the raw value with `.as_u64()`, and build one with `moq_net::Timescale::new(scale)?`.

```rust
// Before
let bytes = moq_loc::encode(timestamp, &payload)?;
// After
let bytes = moq_mux::container::loc::encode(&moq_mux::container::loc::Frame::new(timestamp, payload))?;
```

### `wasm32` is unsupported ([#7475](https://github.com/moq-dev/moq/pull/7475))

moq-mux no longer builds for `wasm32-unknown-unknown`.

### The fMP4 importer and the exports are not `UnwindSafe`

`container::fmp4::Import` and the fMP4, MKV, FLV, H.264, and H.265 exports are no longer `UnwindSafe`; wrap one in `std::panic::AssertUnwindSafe` to move it across `catch_unwind`.

### Shared playout timing

Native players can use `moq_mux::sync::{Producer, Consumer, Track}` instead of building their own audio/video clock: feed each `Track` its received timestamps, and present what `Consumer::due` returns. Additive.

## 0.9 -> 0.10

### Catalog edits are fallible (#3644, #3813)

`lock()` is `modify()?`, and a guard that fails to publish on drop aborts the track.
`timeline::Config::wall` is the broadcast `Clock`.

### Imports are typed

`import::Init` splits into `AudioInit`, `VideoInit`, and `ContainerInit`, with typed formats instead of strings.
`Track::new` is `Track::audio` or `Track::video`.
