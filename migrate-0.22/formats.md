# 0.22 migration ledger: formats and containers

## rs/moq-mux (moq-mux 0.10.25 -> 0.22)

Baseline: `origin/release` source (moq-mux 0.10.25). Many PRs dated before the merge base d0b086e71b never reached release, so "never shipped" below was checked against release source, not dates.

### Corrections to `## Unreleased`

- "Selection never holds a disabled rendition ([#7942](https://github.com/moq-dev/moq/pull/7942))": `select::Broadcast::retain(&mut catalog)` has the same signature as release, and `select::Selected` never shipped ([#7156](https://github.com/moq-dev/moq/pull/7156) added it, #7942 removed it). Replace with:
  > `select::Broadcast::retain` and `catalog::Select` never select a rendition the catalog marks `enabled: false`, and drop one already selected on the snapshot that disables it. No API change.

- "Shared H.265 SPS parsing": drop. `codec::h265::Sps` and `VideoSignal` never shipped (release's `sps` module is private), and [#10179](https://github.com/moq-dev/moq/pull/10179) made them private on main, where `kodecs-h265` parses H.265.

- "The async API is opt-in": `follow::Instances` is `follow::Identities` ([#9720](https://github.com/moq-dev/moq/pull/9720)), `rate::Follower` is `rate::Grant` ([#9923](https://github.com/moq-dev/moq/pull/9923)), and `timeline::Resume` never shipped ([#6517](https://github.com/moq-dev/moq/pull/6517) removed it on main). Replace `follow::Instances` with `follow::Identities` and `rate::Follower` with `rate::Grant` in the list, delete `timeline::Resume` from it, and delete the sentence "`timeline::Resume::ready` borrows the resume instead of consuming it, and".

- "`follow::Instances` folds into `Following` ([#7678](https://github.com/moq-dev/moq/pull/7678))": drop. Release had no `follow` module; `Source::follow` returning `follow::Identities` is new API.

- "`container::Playout` replaces `with_warmup` ([#7864](https://github.com/moq-dev/moq/pull/7864))": release had no `with_warmup`, `Playout`, or `Consumer::with_delay` ([#8298](https://github.com/moq-dev/moq/pull/8298) removed the builder), and only audio carries a warmup ([#8960](https://github.com/moq-dev/moq/pull/8960)). Replace with:
  > ### `container::Playout` carries the audio warmup
  >
  > Build an audio consumer from the catalog rendition's `warmup` with `container::Playout::new(delay, warmup)`: subscribe with `playout.subscription(subscription)`, which widens the max delay by the warmup, and build the consumer with `playout.consumer(track, format)`. A rendition without a warmup uses `Consumer::new(track, format)` and `set_delay(delay)`.

- "`catalog::Config::with_max_age(None)` is unlimited ([#7729](https://github.com/moq-dev/moq/pull/7729))": HLS record tracks never shipped, and the catalog track now advertises the media max age ([#8907](https://github.com/moq-dev/moq/pull/8907)). Replace the last line with:
  > The catalog track takes the same max age as the media tracks (30 s unless set).

- "Shared playout timing": `timeline::Producer`/`Consumer` is `moq_mux::sync` ([#8272](https://github.com/moq-dev/moq/pull/8272)); release's `timeline` module was the unrelated archive timeline, covered under the join-interval entry. Replace with:
  > ### Shared playout timing
  >
  > Native players can use `moq_mux::sync::{Producer, Consumer, Track}` instead of building their own audio/video clock: feed each `Track` its received timestamps, and present what `Consumer::due` returns. Additive.

- "JSON writes take a broadcast-clock timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691))": release took `impl Into<moq_net::Timed<&T, Instant>>`, a local `Instant`. Replace "instead of `impl Into<Timed<&T>>`" with "instead of `impl Into<moq_net::Timed<&T, Instant>>`", and "Replace `update(&value)` and `update(Timed::from(&value).at(at))`" with "Replace `update(&value)` and `update(Timed::from(&value).at(instant))`", taking `at` from `catalog.clock().capture(instant)?`.

- "fMP4 decode errors are terminal": `import::Container` is `import::Demuxer` ([#9923](https://github.com/moq-dev/moq/pull/9923)). Replace "including through `import::Container`" with "including through `import::Demuxer`".

- "A `Delay` sets where a consumer starts ([#7311](https://github.com/moq-dev/moq/pull/7311), [#7597](https://github.com/moq-dev/moq/pull/7597))": release had `set_max_age(Duration)`, not `set_max_delay`; there is no `Consumer::with_delay` (#8298); `Delay` is `moq_mux::container::Delay` ([#9316](https://github.com/moq-dev/moq/pull/9316)), not `moq_net::track::Delay`; a missing group is given up by `max` alone ([#9196](https://github.com/moq-dev/moq/pull/9196) overturned #8984). Folds in "Subscriber staleness is `max_delay`". Replace with:
  > ### A `Delay` sets where a consumer starts
  >
  > `container::Consumer::set_max_age(Duration)` is `set_delay(container::Delay)`.
  > `Delay { min, max }` defaults to `min: None`, `max: Some(0)`. `max` (`None` for no limit) is the staleness `set_max_age` took, and the consumer skips a missing group once it is that late. `min` is the playout delay: an unfloored consumer starts at the group covering the live edge less `min`.
  > Subscribe with `delay.subscription(subscription)` so the publisher keeps what the consumer will wait for.
  > Replace `consumer.set_max_age(d)` with `consumer.set_delay(Delay::default().with_max(d))`, and set `min` to your playout delay.

- "Compression moves to the track": `Error::Flate` never shipped (release had `Error::Binary`), and the dependency dropped is moq-binary. Replace the last two sentences of the third paragraph and the fourth paragraph with:
  > `Error::UnsupportedCompression` and `Error::Binary` are gone with them.
  >
  > The `binary` module and `catalog::Producer::binary_snapshot` and `binary_stream` are deleted, along with the moq-binary dependency: publish opaque bytes on a plain track, or JSON through `json_snapshot` and `json_stream`.

- "A decoder identity change publishes a new track ([#7110](https://github.com/moq-dev/moq/pull/7110))": `container::Producer` has no `replace` or `stage`. Replace "`container::Producer::set`, `replace`, and `stage` refuse" with "`container::Producer::set` and `modify` (at `Guard::commit`) refuse".

- "`moq_net::Path` has no lifetime": `follow::Instances::new` never shipped. Delete ", and `follow::Instances::new` takes `impl TryInto<moq_net::Path, Error: Into<moq_net::Error>>`".

- "Rate following can disable a simulcast rung": release had no `rate::Follower`, and `Policy` was already `#[non_exhaustive]`. Replace with:
  > `rate::Control::target` returns a `rate::Target` instead of a `Rate`, and `rate::Control::update` returns `Option<rate::Target>`: `Target::Enabled(rate)` is the bitrate to encode at, and `Target::Disabled` means stop encoding and advertise the rendition disabled.
  > `rate::Policy` gains `lower`, the next lower rendition's ceiling; a policy without it never yields `Target::Disabled`.
  > Match `Target::Enabled(rate)` where you took the rate before.

- "Repeated MSF track names and PMT PIDs keep the last entry": `catalog::msf::Error::DuplicateTrackName` never shipped. Delete the first sentence and "Delete matches on `DuplicateTrackName`." Keep the behavior lines.

- "The join interval replaces timelines and HLS records": `hls`, `with_hls`, `Producer::retire`, `Error::HlsSequence`/`HlsGroup`, and `with_timeline_hint`/`with_hls_hint` never shipped; `media.join.interval` and `media.clock` are `sync.interval` and `sync.clock` ([#8977](https://github.com/moq-dev/moq/pull/8977)). Replace with:
  > ### The join interval replaces timelines
  >
  > The `timeline` module is gone, along with `catalog::Config::with_timeline`, `catalog::Producer::timeline()`, `container::Producer::with_recorder`, `DEFAULT_DURATION_MIN`, and `Error::{TimelineOverrun, TimelineDeferredPending, TimelineDeferredRecord, InvalidTimescale}`.
  > Every video and audio track joins the broadcast's `sync.interval`, declared once with the largest of their intervals: `catalog::Reserved::with_interval` (the track's longest group, its GOP) or, without one, the longest group measured over the track's first second or group, whichever is longer. A catalog seeded or modified with its own `sync.interval` keeps it.
  > The broadcast clock is advertised as `sync.clock` rather than a root `clock`.
  > `container::fmp4::Muxer::fragment` takes a third argument, where the content ends, which times the last sample when neither its codec nor a duration marker does; pass `None` to keep the old behavior.

- "JSON snapshot encoder options move to `json::Options`": release had `json::Config::delta_ratio`, never `deltas`, and `json::Options` is merged back into `json::Config`; merge with "JSON `delta_ratio` is `deltas`". `Info::refresh` is `track::Refresh` ([#9054](https://github.com/moq-dev/moq/pull/9054)). Replace with:
  > ### JSON snapshot `delta_ratio` is `deltas`
  >
  > `json::Config::delta_ratio` and `with_delta_ratio` are replaced by `json::Config::deltas` and `with_deltas` (default `true`). `catalog::Producer::json_snapshot(track, config)` takes no third argument. Call `json::Config::default().with_deltas(false)` where you called `with_delta_ratio(0)`. A custom catalog entry always publishes with deltas.
  > Snapshot groups roll on joiner demand: create the track with `track::Info::default().with_refresh(track::Refresh::default().with_ratio(n))` and drive `json::Snapshot::refresh` (or `poll_refresh`) beside your updates.

- "The catalog consumer is opaque (#5630)": `catalog::hang::Consumer` is private now, so the `.into()` conversion is gone. Replace the first sentence with:
  > Construct `catalog::Consumer` with `Consumer::new(broadcast, format).await`, poll a `catalog::Subscribing` from code that can't await, or read a hang catalog track you already hold with `Consumer::hang(track)`; `catalog::Producer::consume` returns one too. Read it through `catalog::Stream`. `catalog::hang::Consumer` and `catalog::msf::Consumer` are private.

- "`Programs::finish` returns the program broadcasts": the snippet no longer compiles; `finish` consumes the `Programs` and returns `programs::Finished` ([#8395](https://github.com/moq-dev/moq/pull/8395)). Replace with:
  > `ts::Programs::finish(&mut self) -> anyhow::Result<()>` is `finish(self) -> Result<ts::programs::Finished>`. Hand its broadcasts, with the handle that owns their tracks, to `moq_mux::Linger` to keep the finished programs up for a fixed time:
  >
  > ```rust
  > let finished = programs.finish()?;
  > moq_mux::Linger::new(finished.broadcasts(), finished, moq_mux::Linger::DEFAULT).wait().await;
  > ```

- "`Source` waits for a sibling's first announcement (#6254)": `Instance` is `Identity` ([#9720](https://github.com/moq-dev/moq/pull/9720)). Replace "keep the first instance they resolve" with "keep the first identity they resolve", and "follow the sibling's instances" with "follow the sibling's identities".

- "JSON `delta_ratio` is `deltas`": drop, merged into the `json::Options` entry above.

- "fMP4 import unwraps to Legacy (#6250)": `with_passthrough` is `with_cmaf` ([#8088](https://github.com/moq-dev/moq/pull/8088)), and `ContainerFormat::Cmaf` is gone ([#6449](https://github.com/moq-dev/moq/pull/6449)). Replace the last two lines with:
  > Call `.with_cmaf(true)` to keep publishing CMAF. `"cmaf"` still parses as `import::ContainerFormat::Fmp4`, which now unwraps.

- "`Container` decodes one frame instead of reading a group": `Container::write` also changed ([#9848](https://github.com/moq-dev/moq/pull/9848)). Append:
  > `Container::write` takes `&mut container::Writer` instead of `&mut moq_net::group::Producer`: write each object with `group.write_frame(timestamp, payload)`, and the first frame creates the group.

- "`Source` resolution takes the reference's instance (#5699)": drop. [#9807](https://github.com/moq-dev/moq/pull/9807) removed the argument and `Error::InstanceMismatch`; the signatures equal release.

- "`ts::stats::Export`'s release counters move into `release` (#5849)": drop, merged into "TS stats live in `ts::stats`" (release's `ts::Export::stats` returned `ts::Stats`).

- "JSON and binary consumers return `Timed<T>` (#5677)": the binary consumer is gone, `Timed` is `moq_json::Timed`, and `at` is required ([#8638](https://github.com/moq-dev/moq/pull/8638)). Replace with:
  > ### JSON consumers return `Timed<T>`
  >
  > `json::Consumer::next` / `poll_next` return `moq_json::Timed<T>` instead of `T`; read `.value`, and `.at`, the frame's `Timestamp` (the group key on a track without a timescale).
  > On a snapshot track `next` yields every state; call `latest` / `poll_latest` for the newest. `latest` on a stream track fails with `UnsupportedMode`.

- "`ts::Passthrough` describes the whole track in its `m2ts` section (#5967)": drop. `ts::Passthrough` never shipped, and the section is `mpegts.passthrough` ([#8951](https://github.com/moq-dev/moq/pull/8951)).

- "`catalog::Timebase::is_on` is removed (#5967)": drop. `catalog::Timebase` never shipped.

- "`fmp4::Wire::new` refuses a track that isn't audio or video (#5815)": `Wire::new` and `Wire::trak` are removed (#8298). Replace with:
  > ### `fmp4::Wire` is built from the init
  >
  > `container::fmp4::Wire::new(trak)` and `Wire::trak` are removed: build the wire with `Wire::from_init`, which refuses a handler that isn't audio or video.

- "The catalog consumer is opaque (#5630)": release had no `Closed` variant. Replace "Its `Hang`, `Msf`, and `Closed` variants" with "Its `Hang` and `Msf` variants".

- "TS export lingers within one publisher instance (#5147)": `new` takes a third `delay` argument ([#7981](https://github.com/moq-dev/moq/pull/7981)), `follow` returns `Result<Self>`, the type is generic over the catalog stream, and release's `with_max_age` is gone. Replace with:
  > ### TS export follows its catalog stream
  >
  > `ts::Export<E>` is `ts::Export<S: catalog::Stream>`. `ts::Export::new(source).await` is synchronous `ts::Export::new(source, catalog, delay)`: subscribe with `source.catalog::<ts::Ext>(format).await?` to keep MPEG-TS metadata, or `()` for media only, select renditions on the stream before passing it in, and pass the delay `with_max_age` took (the CLI uses 1 s).
  > `with_ts`, `with_catalog_format`, and `with_max_age` are removed. `resume` is `follow(broadcast, catalog) -> Result<Self>`, synchronous, and `Source::returned` is gone. `ts::Follower` follows a path's identities the way `moq export ts` does.

- "The export delay is `with_delay` (#4645)": TS takes the delay in `new`, fMP4/H.264/H.265 had `with_max_age` too, and `with_delay` takes a `container::Delay`. Replace with:
  > ### The export delay is `with_delay`
  >
  > The fMP4, MKV, FLV, H.264, and H.265 exports' `with_max_age(d)` is `with_delay(container::Delay::default().with_max(d))`. MKV and FLV write each frame `min` after its decode time, on a clock that follows the source's; fMP4 starts `min` behind the live edge. `ts::Export` takes its delay as the third `new` argument.
  > `ts::stats::Export` is no longer `Eq`.

- "Subscriber staleness is `max_delay`": drop. `set_max_delay` and `with_max_delay` never shipped; the net change is in the `Delay` and export-delay entries.

- "Importers keep the source's timestamps": shared bases reserve through `catalog.reserve()` plus `with_timebase` ([#9633](https://github.com/moq-dev/moq/pull/9633)), and the `clock` module is private. Replace the first and last lines with:

  > `clock::Anchor`, `clock::Lane`, `SourceMap`, `Clock::source`, the importers' `live()`, and `ts::Programs::live()` are gone; delete the `live()` calls. The `clock` module is private: name `moq_mux::Clock`.

  > Importers sharing a timestamp base reserve with `catalog.reserve()` and share one `catalog::Timebase` through `with_timebase`.

- "Importers refuse a timestamp rewind": two later PRs narrow it ([#9264](https://github.com/moq-dev/moq/pull/9264), [#9069](https://github.com/moq-dev/moq/pull/9069)). Append:
  > A keyframe below the current group's frames continues that group instead of opening a new one, and frames that would present behind a later group are dropped and counted. A passthrough TS import splices a PCR step behind a discontinuity marker instead of ending.

- "Importers publish the catalog at their first frame": replace "the final root `clock`" with "the final `sync.clock`" (#8977).

- "Data timestamps use the broadcast clock (#4821)": drop. Superseded by the #7691 entry; the flate producers and `Timed` writes are gone.

- "moq-binary is moq-flate": drop. `Error::Flate` never shipped; `Error::Binary`'s removal is in "Compression moves to the track".

- "TS stats live in `ts::stats` (#4909)": `MultipleProgramsError` is now `ts::Error::MultiplePrograms` ([#8939](https://github.com/moq-dev/moq/pull/8939)), and the release counters moved (#5849). Replace the last two lines with:
  > `ts::Export::stats` returns `ts::stats::Export`, whose `dropped`, `trimmed`, `gaps`, `drift`, and `out_of_tolerance` live in its `release` field (`ts::stats::Release`); feed it to `stats::Log` with `.into()`.
  > `ts::MultipleProgramsError` is the `ts::Error::MultiplePrograms` variant: match it instead of downcasting.

- "FLV export takes a catalog stream (#4987)": the type became generic. Prepend "`flv::Export` is `flv::Export<S: catalog::Stream>`." to the first line.

- `moq_net::Error::TimestampMismatch` is `moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch)` since [#10682](https://github.com/moq-dev/moq/pull/10682): rewrite it in the `json_snapshot`/`json_stream` timescale note and the passthrough `container::fmp4::Import` rewind note.

### Missing notes

#### Container reads yield `container::Read` ([#5288](https://github.com/moq-dev/moq/pull/5288))

`container::Consumer::read` and `poll_read` yield `container::Read` instead of `Frame`: `Read::Frame { group, frame }`, `Read::Gap { timestamp, duration }` where media was lost, and `Read::End { group, end }` where the publisher declared its media stops. `Consumer::discontinuity()` and `Consumer::end()` are removed; reset decoders on `Read::Gap` and handle the end on `Read::End`. No gap precedes the first item. `Read` is `#[non_exhaustive]`, so match it with a wildcard arm. `Gap::duration` is a `std::time::Duration` (supersedes the `moq_net::Timestamp` type in [#5311](https://github.com/moq-dev/moq/pull/5311)'s Impact).

#### A container decode error ends the reader ([#5942](https://github.com/moq-dev/moq/pull/5942))

A payload that fails to decode ends `container::Consumer` with that error instead of reading as a gap. Only a transport abort or an evicted group reads as `Read::Gap`. Rebuild the consumer to continue.

#### `Clock` is not `Copy` and takes `Wall` ([#7218](https://github.com/moq-dev/moq/pull/7218), [#6298](https://github.com/moq-dev/moq/pull/6298))

`moq_mux::Clock` is `Clone`, not `Copy`: `.clone()` where you copied it. `Clock::at` takes a `kio::clock::Wall` instead of a `SystemTime`, and `Clock::wall_clock` returns a `Wall`.

#### TS import returns `ts::Error` ([#8939](https://github.com/moq-dev/moq/pull/8939))

`ts::Import::decode`, `ts::Programs`, and the TS exports return `ts::Error` (inside `moq_mux::Error::Ts`) instead of `anyhow::Error`. `Error::Other` and `From<anyhow::Error> for Error` are removed. `codec::length_prefixed_to_annexb` is removed. `?` into `anyhow` still works.

#### `import::ContainerStream` is gone ([#6449](https://github.com/moq-dev/moq/pull/6449))

Build `import::Demuxer::new(broadcast, reserved, &ContainerInit::new(format, Bytes::new()))` and push every byte through `decode`. `Demuxer::cut` returns a `Result`. The `"m2ts"` alias no longer parses. A TS import records the `mpegts` section (verbatim PIDs such as SCTE-35 cues) only when the init opts in with `.with_mpegts()`, for an extension implementing `ts::Catalog`.

#### `catalog::hang::Container` is the opaque `catalog::hang::Wire` ([#9923](https://github.com/moq-dev/moq/pull/9923))

Replaces the `catalog::hang::Container` rows of [#9553](https://github.com/moq-dev/moq/pull/9553)'s Impact (add `Raw`/`Cts` arms) and [#8638](https://github.com/moq-dev/moq/pull/8638)'s Impact (`LegacyAudio`).
The `Container` enum (`Legacy`, `Cmaf`, `Loc`) is the opaque `catalog::hang::Wire`. Construct it with `Wire::legacy(kind)`, `Wire::loc(kind)`, `Wire::raw(kind)`, `Wire::cts(kind)`, or `Wire::cmaf(fmp4_wire)`, or `Wire::try_from(&config)` for a `VideoConfig`/`AudioConfig`; it can't be matched, so call the `container::Container` methods on it.

#### `json::Snapshot` and `json::Stream` drop the catalog type ([#6398](https://github.com/moq-dev/moq/pull/6398))

`json::Snapshot<T, E>` and `json::Stream<T, E>` are `json::Snapshot<T>` and `json::Stream<T>`. Drop the second type argument; constructors are unchanged.

#### `catalog::Producer::new` returns `moq_mux::Error`

`catalog::Producer::new` returns `moq_mux::Result<Self>` instead of `Result<Self, moq_net::Error>`. `?` into `anyhow` is unchanged; a `moq_net::Error` arrives as `Error::Moq`.

#### `VideoHint::to_config` is private ([#8298](https://github.com/moq-dev/moq/pull/8298))

`catalog::VideoHint::to_config` is crate-private: pass the hint to `catalog::Reserved` and let the importer build the config.

### Auto-trait changes

- `container::fmp4::Import` lost `Sync`, `UnwindSafe`, and `RefUnwindSafe`. Cause: [#6250](https://github.com/moq-dev/moq/pull/6250) made fMP4 tracks hold a `container::Producer` (`Fmp4Track::output`, `text::Track::producer`), whose `rendition: Option<Box<dyn Rendition<R>>>` uses the private `trait Rendition<R>: Send` (`rs/moq-mux/src/container/producer.rs:358`). Release fMP4 held raw `track::Producer`s. Accidental: the MKV, FLV, and TS importers were already `!Sync` for the same reason. [#10183](https://github.com/moq-dev/moq/pull/10183) restored `Sync` (the trait now requires `Send + Sync`, and the importers and `container::Producer` are asserted `Sync`), so no `Sync` note ships. The unwind-safety loss is documented, not restored (decided 2026-12-01). Note:

  > `container::fmp4::Import` is no longer `UnwindSafe`; wrap it in `std::panic::AssertUnwindSafe` to move it across `catch_unwind`.
- fMP4, MKV, H.264, and H.265 `Export` lost `UnwindSafe` and `RefUnwindSafe`; FLV `Export` lost `UnwindSafe`. Not from `Source`'s new fields (std `Mutex` and atomics, both unwind-safe); inherited from a moq-net reader or the generic catalog stream the export holds. Not worth restoring. Note:
  > The exports are no longer `UnwindSafe`; wrap one in `std::panic::AssertUnwindSafe` to move it across `catch_unwind`.

### Disposition

- Covered by Unreleased (some via the corrections above): #8140, #7942, #7607, #7864, #7729, #8907, #7736, #8272, #7691, #7628, #7311, #7597, #9316, #9196, #4917, #7046, None 677d0953b2, #7110, #6843, #6908, #6781, #6827, #7652, #8977, #8960, #6760, #6054, #9054, #5795, #6636, #6533, #6426, #6142, #6250, #6249, #5849, #5677, #6005, #5815, #5630, #5429, #5147, #5561, #5252, #4645, #9264, #9069, None fb1bbb7efc, #5082, None e31fe8d098, None d4424da51f, None 798ce057fb, #4915, #4883, #4826, #4821, #4973, #4851, #4909, #4987
- Covered by Missing notes: #5288, #5311, #5942, #7218, #6298, #8939, #6449, #9553, #6398
- Covered by its PR's Impact: #9923, #9924, #9848, #9875, #9794, #9714, #9633, #9361, #9281, #9129, #8956, #8946, #8638, #8395 (in the PR body; the input JSON truncates it), #8298, #8247, #8088, #7981, #7234, #7475, #6534, #6453, #6595, #4725
- No note needed:
  - moq-net, kio, or another crate only; no moq-mux API or behavior change: #10034, #9967, #9719, #9770, #9720, #9686, #9467, #9409, #9362, #9386, #9265, #9130, #9150, #8938, #8964, #8910, #8949, #8961, #8920, #8835, #8707, #8392, #8366, #8220, #8276, #8292, #8266, #8264, #8023, #8007, #7806, #7949, #7894, #7836, #7699, #7725, #7753, #7029, #7560, #7238, #7027, #7035, #6993, #7068, #7172, #6445, #7042, #6648, #6752, #6751, #6740, #6749, #6464, #6633, #6496, #6482, #6409, #6171, #6138, #6176, #6440, #6168, #6111, #6274, #5678, #6020, #5924, #5930, #5725, #5732, #5806, #5681, #5715, #5720, #5548, #5356, #5083, #4904, #4822, #4942, #4034, #4437, #4741, #4032, #4242, None 8c62e88b27
  - Changes API or behavior no release had: #9807 and #7489 (`Source` identity argument from main-only 5699), #7678 (`follow`), #5967 (`ts::Passthrough`, `Timebase`), #9550, #9385, #8951, #8984 (overturned by 9196), #8906 (`abort_unwanted`), #8588 (`DELAY_MAX`), #8299 (`Ingest`), #9284 (`mp4`), #7156 (`Selected`), #6937 and #6783 (HLS records), #6656 (TS `Follower`), #6517, #6554, #7232
  - Additive or internal fix with no caller change: #9529, #9490, #6236, #5893, #5618, #5560, #5553, #5309

## rs/hang (hang 0.21.25 -> 0.22)

### Corrections to `## Unreleased`

- "The catalog track advertises a zero max age ([#7729](https://github.com/moq-dev/moq/pull/7729))": overturned by [#8907](https://github.com/moq-dev/moq/pull/8907), which gives the catalog track the media max age; [#5083](https://github.com/moq-dev/moq/pull/5083) made it timed and [#7046](https://github.com/moq-dev/moq/pull/7046) compressed. Replace with:
  > ### The catalog track is timed and compressed
  >
  > `Catalog::default_track_info()` declares a millisecond timescale, `container::MAX_AGE` (30 s), and `moq_net::track::Compression::Deflate` beside the catalog priority, where release set the priority alone.
  > A catalog frame's timestamp is when that catalog takes effect, on the broadcast clock. Relays keep the last 30 s of catalog groups; a zero-delay reader still sees only the newest.
- "Snapshot consumers subscribe themselves at a zero delay ([#7736](https://github.com/moq-dev/moq/pull/7736))": reshaped by [#8907](https://github.com/moq-dev/moq/pull/8907) (`new` takes a delay, reads return `Timed`) and [#9924](https://github.com/moq-dev/moq/pull/9924) (`subscribe` resolves the track info). Replace with:
  > ### `catalog::Consumer` subscribes itself and returns timed catalogs ([#7736](https://github.com/moq-dev/moq/pull/7736), [#8907](https://github.com/moq-dev/moq/pull/8907))
  >
  > `catalog::Consumer::new(track, delay)` takes the catalog track, a `moq_net::track::Consumer`, instead of a `track::Subscriber`, plus a `std::time::Duration` playout delay, and subscribes to it itself at the catalog priority.
  > Pass `broadcast.track(Catalog::DEFAULT_NAME)?` and `Duration::ZERO` to read only the newest catalog, as before; a nonzero delay holds each update until its timestamp and yields every one in order.
  > `poll_next` and `next` return `moq_json::Timed<Catalog<E>>`: read `.value` for the catalog and `.at` for when it takes effect.
  > `Catalog::subscribe(&broadcast)` keeps its shape and reads the newest, but now waits for the catalog track's info, so a refused or missing catalog fails there instead of on the first read. `Consumer::info()` (`poll_info`) returns that `moq_net::track::Info`; a consumer built with `new` surfaces a refusal from its first read.
- "`moq_net::Path` has no lifetime": `Echo::path`, `Echo::new`, and `health::Observer` did not exist in hang 0.21 (the `echo` and `health` modules are new). Replace with:
  > ### `moq_net::Path` has no lifetime
  >
  > The `broadcast` field of every rendition and data track config is `Option<moq_net::path::Relative>` instead of `Option<moq_net::path::RelativeOwned>`: replace `RelativeOwned` with `Relative`. See moq-net's migration for the rest.
- "The `media` section replaces the root archive and clock": overturned by [#8977](https://github.com/moq-dev/moq/pull/8977) (`media`/`Join` became the flat `sync` section) and, for the epoch, by [#8298](https://github.com/moq-dev/moq/pull/8298) and [#9770](https://github.com/moq-dev/moq/pull/9770) (`MOQ_EPOCH_UNIX_MILLIS` is gone, not moved). Replace with:
  > ### The `sync` section replaces the root archive and clock ([#7652](https://github.com/moq-dev/moq/pull/7652), [#8977](https://github.com/moq-dev/moq/pull/8977))
  >
  > `catalog::Archive`, `Catalog::archive`, `Catalog::clock`, and the `hang::timeline` module are gone.
  > `Catalog::sync` is a `catalog::Timeline` holding `clock: Option<catalog::Clock>` and `interval: Option<Duration>`, serialized as `sync.clock` and `sync.interval` (whole milliseconds) instead of a root `clock`.
  > Replace `catalog.clock` with `catalog.sync.clock`.
  > `sync.interval` promises that every audio and video track starts a group at least that often. Set it with `catalog.sync.interval = Some(gop)` and keep it fixed for the broadcast: an HLS or DASH export numbers its segments on that grid, so a broadcast without it is not HLS-renderable.
  > A root `archive` or `clock` written by an older publisher is ignored. A `null` or malformed `sync`, or a zero `interval`, refuses the catalog.
  > `catalog::MOQ_EPOCH_UNIX_MILLIS` is gone: the MoQ epoch is `moq_net::time::EPOCH`, a `kio::clock::Wall`.
- "`catalog::Reference` names its instance (#5699)": drop. hang 0.21 had no `Reference` trait or `instance` field, and [#9807](https://github.com/moq-dev/moq/pull/9807) removed the field again (after [#9720](https://github.com/moq-dev/moq/pull/9720) renamed it `identity`); `Reference` is new API.
- "`M2ts::random_access` covers the whole track (#5967)": drop. `catalog::M2ts` never shipped, and [#8951](https://github.com/moq-dev/moq/pull/8951) removed it in favor of moq-mux's `mpegts` section.
- "The catalog root carries a reader `version` (#5806)": every section name is reserved too, not only `version`. Replace with:
  > ### The catalog root carries a reader `version` (#5806)
  >
  > `version` is reserved at the catalog root: decoding refuses a catalog newer than this crate reads with `Error::UnsupportedVersion`.
  > Serializing fails if the extension `E` has a member named `version` or any base section (`video`, `audio`, `sync`, `text`, `json`, `binary`, `stats`, `echo`, `include`).
  > Rename that member, such as `version` to `app_version`.

### Missing notes

#### `Catalog::media` is `without_ext` ([#8088](https://github.com/moq-dev/moq/pull/8088), [#9361](https://github.com/moq-dev/moq/pull/9361))

`Catalog::media()` is `Catalog::without_ext()`, which copies every section but `ext`. Where `media()` dropped `json` and `binary`, `without_ext()` keeps them; clear them yourself if you relied on that.

#### hang errors drop dead variants ([#9361](https://github.com/moq-dev/moq/pull/9361))

`hang::Error` loses `Hex`, `MissingKeyframe`, `TimestampBackwards`, `Url`, `EmptyGroup`, and `UnknownFormat`, none of which was returned, and no longer converts from `hex::FromHexError` or `url::ParseError`.
Delete matches on them, and map those errors yourself where `?` converted them into `hang::Error`.

#### Catalog wall times are `kio::clock::Wall` ([#6298](https://github.com/moq-dev/moq/pull/6298), [#7027](https://github.com/moq-dev/moq/pull/7027), [#9770](https://github.com/moq-dev/moq/pull/9770))

`catalog::Clock::wall_clock` returns `kio::clock::Wall` instead of `std::time::SystemTime`. Convert with `SystemTime::from(wall)` at a third-party boundary.
`Clock::new` refuses an unscaled `moq_net::Timestamp` with `Error::TimestampOverflow`.

#### Catalogs are refused whole when malformed ([#7035](https://github.com/moq-dev/moq/pull/7035), [#8920](https://github.com/moq-dev/moq/pull/8920))

Decoding refuses the whole catalog, instead of dropping or defaulting the bad part, for: a malformed rendition (a wrong-typed or out-of-range field, a known codec string without valid parameters, a container without a string `kind`, a zero dimension, sample rate, or channel count), a section of the wrong type or `null`, a repeated member, or one ID naming both a video and an audio rendition.
`Catalog::check_renditions` refuses the same in a catalog built by hand, with the new `Error::Zero` and `Error::DuplicateRendition`.
`UnknownContainer::kind()` returns `&str` instead of `Option<&str>`: drop the `Option` handling.
The `displayRatioWidth` and `displayRatioHeight` aliases are no longer read: write `displayAspectWidth` and `displayAspectHeight`.

#### Section decoding helpers are private ([#6517](https://github.com/moq-dev/moq/pull/6517))

`catalog::Section` and `catalog::deserialize_section` are gone from the public API. An application section decodes through its own serde impl; copy the fallback (an absent or non-object section reads as `Default`) if it needs one.

### Disposition

- Covered by `## Unreleased` (with the corrections above): #4034, #4915, #5083, #5715, #5720, #5806, #6142, #6783, #6827, #6843, #7046, #7607, #7652, #7729, #7736, #8266, #8298, #8907, #8977
- Covered by its PR's Impact: #8247, #8461, #9553, #9924
- Covered by the Missing notes above: #6298, #6517, #7027, #7035, #8088, #8920, #9361, #9770
- No note needed: #9807, #9720, #7489, #7943, #8951, #8960, #8956, #5967, #6937 (each removes or renames API or catalog fields no release had: `identity`/`instance`, `include`/`contributions`, `M2ts`, video `warmup`, `health`, HLS records); #4032, #5543, #6453, #7110, #7836 (additive fields or methods on `#[non_exhaustive]` types); #4242, #4384, #4437, #4822, #4904, #4916, #4917, #5087, #5288, #5311, #5664, #5677, #6111, #6464, #6624, #6994, #7172, #7498, #7597, #7678, #7806, #7860, #7873, #7942, #8375, #8638, #8852, #8961, #8984, #9150, #9151, #9316, #9362, #9409, #9490, #9714, #9719, #9794, #9848, #9875, #9923, #9967, #9979 (only updated callers or internals; no hang public surface change)

## js/hang (@moq/hang 0.5.4 -> 0.22)

### Corrections to `## Unreleased`

- "`Container.trackInfo` takes `maxAge: null` ([#7729](https://github.com/moq-dev/moq/pull/7729))": `maxAge` became a `Duration` ([#8295](https://github.com/moq-dev/moq/pull/8295)), and the report tracks it mentions are new since 0.5. Replace with:
  > ### `Container.trackInfo` takes a `Duration` or `null` `maxAge` ([#7729](https://github.com/moq-dev/moq/pull/7729))
  >
  > `TrackInfoOptions.maxAge` is a `Duration` (`Net.Clock.Duration`), or `null` for no publisher limit, and `trackInfo` returns a `@moq/net` `Track.InfoInit`. An omitted `maxAge` is still 30 seconds for media, now exported as `Container.MAX_AGE`.
- "The root `clock` is `media.clock`, and the catalog declares a join interval ([#7652](https://github.com/moq-dev/moq/pull/7652))": overturned by [#8977](https://github.com/moq-dev/moq/pull/8977) (flat `sync` section) and [#8920](https://github.com/moq-dev/moq/pull/8920) (a malformed section refuses the catalog). Replace with:
  > ### The root `clock` moves into a `sync` section ([#7652](https://github.com/moq-dev/moq/pull/7652), [#8977](https://github.com/moq-dev/moq/pull/8977))
  >
  > The catalog root gains an optional `sync` section (`Catalog.TimelineSchema`, type `Catalog.Timeline`) holding what applies to every audio and video track: `clock`, moved from the root, and `interval`, the longest GOP in whole milliseconds.
  > The `RootSchema` `clock` field is gone, and a root `clock` from an older publisher is ignored.
  > Read `catalog.sync?.clock` instead of `catalog.clock`, and write `catalog.sync = { clock }` instead of `catalog.clock = clock`.
  > A publisher that wants its broadcast exported as HLS or DASH declares `sync.interval`, promising every audio and video track starts a group at least that often, and keeps it fixed for the broadcast.
  > A `null` or malformed `sync`, or a non-positive `interval`, refuses the whole catalog: omit `interval` when making no promise.
- "`Container.Consumer` takes a `delay` ([#7311](https://github.com/moq-dev/moq/pull/7311), [#7597](https://github.com/moq-dev/moq/pull/7597))": its `Delay` is now hang's own `Container.Delay` in `Duration`s, and 0.5's prop was `maxAge`, so collapse it with "Container consumers take `maxDelay`". Replace both with:
  > ### `Container.Consumer` takes a `delay` ([#4917](https://github.com/moq-dev/moq/pull/4917), [#7311](https://github.com/moq-dev/moq/pull/7311), [#7597](https://github.com/moq-dev/moq/pull/7597))
  >
  > `ConsumerProps.maxAge` is `delay: GetterInit<Container.Delay>`, where `Container.Delay` is `{ min?: Duration | null; max?: Duration | null }` and an omitted field is zero. A leftover untyped `maxAge` is ignored.
  > Replace `maxAge: ms` with `delay: { max: Duration.millis(ms) }`, or derive it from a signal. `max: null` is no limit.
  > `min` is the playout delay: the consumer starts at the group covering the live edge less `min` plus any `warmup`. `max` bounds how late the reader falls: a missing group is given up once the group past it begins `max` behind the newest content.
  > `Container.subscription(delay)` builds the subscription that places that start.
- "Container consumers take `maxDelay`": drop, folded into the `delay` entry above (0.5 shipped `maxAge`, and `maxDelay` never shipped).
- "Catalog ranking names its media kind": drop. 0.5 had no `Catalog.ranked`; `Catalog.Video.ranked` and `Catalog.Audio.ranked` are new.
- "CMAF decodes at the frame timestamp (#4826)": an untimed frame passes an unscaled timestamp, not `undefined`. Replace with:
  > ### CMAF decodes at the frame timestamp (#4826)
  >
  > A fragment's earliest sample presents at its moq-net frame timestamp; `tfdt` only orders the samples.
  > `Cmaf.decodeDataSegment(segment, init, timestamp)` and `Container.Format.decode(payload, timestamp)` take that `Net.Time.Timestamp`. An unscaled one, a scale-less track's group key, carries no time, so its samples present at `tfdt`.
  > Pass `frame.timestamp` after the payload. `Cmaf.decodeTimestamp` is gone.
- "`cut` is `discontinuity` (#4141)": `cut` still exists with a new meaning, so a call left unchanged compiles and silently stops marking the break. Replace with:
  > ### `cut` is `discontinuity` (#4141)
  >
  > `Container.Legacy.Producer.cut(end?)` is `discontinuity(end?)`, which closes the group and publishes a break marker.
  > `cut(end?)` now closes the group without breaking the timeline, so rename every `cut` call that marked a pause or source switch.

### Missing notes

#### Times are `@moq/clock` types ([#5706](https://github.com/moq-dev/moq/pull/5706), [#8295](https://github.com/moq-dev/moq/pull/8295))

Container times are `Duration`s from `@moq/clock` (also `Net.Clock.Duration`) instead of `Time.Micro` and `Time.Milli` numbers: `Container.Frame.timestamp` and `duration`, `BufferedRange.start` and `end`, `Format.end`'s result, the `Container.Read` gap and end fields, and the times passed to `Legacy.Producer.encode`, `cut`, `discontinuity`, and `Legacy.encodeFrame`.
Read whole microseconds with `Math.floor(frame.timestamp.asMicros())`, and pass `Duration.micros(us)` or `Duration.millis(ms)`.

#### Compression moves to the track ([#7046](https://github.com/moq-dev/moq/pull/7046))

`Catalog.CompressionSchema`, `Compression`, `KnownCompression`, `compressionSupported`, and `TRACK_COMPRESSED` are gone, as is the `compression` field of JSON and binary track configs.
Read `Catalog.TRACK` (`catalog.json`) whether or not the publisher compresses it: `@moq/net` hands every reader plain frames. Compress a track with `compression: "deflate"` on its `@moq/net` track info instead.
An old catalog's `compression` key on a data track stays an unknown member, and its frames are still app-level DEFLATE nothing here inflates.

#### `Legacy.Producer` finishes instead of closing ([#6750](https://github.com/moq-dev/moq/pull/6750), [#8395](https://github.com/moq-dev/moq/pull/8395))

`Container.Legacy.Producer`'s constructor takes no `props` (`ProducerProps.timeline` went with the archive).
`close(err?)` is `finish()`, which ends the track and returns a `Legacy.Finished`; to stop without finishing, `close()` it.

#### Catalogs are refused whole when malformed ([#7035](https://github.com/moq-dev/moq/pull/7035), [#8920](https://github.com/moq-dev/moq/pull/8920))

`Catalog.VideoSchema` and `AudioSchema` no longer accept the legacy `video: [{ track, config }]` and `audio: { track, config }` forms.
Parsing refuses the whole catalog for a malformed rendition (a wrong-typed or out-of-range field, a known codec string without valid parameters, a container without a string `kind`, a zero dimension, sample rate, or channel count), a section of the wrong type or `null`, or a repeated member.
`checkRenditions`, `encode`, and `watch` throw the new `Catalog.DuplicateRendition` for one ID naming both a video and an audio rendition.

#### Schema helpers and `Container.Loc` narrow ([#6517](https://github.com/moq-dev/moq/pull/6517), [#9924](https://github.com/moq-dev/moq/pull/9924))

Replaces #9924's `@moq/hang` Impact bullets, whose `Catalog.track` argument order and `Stats`/`Echo`/`Health` items concern API new since 0.5.

`Catalog.TrackSchema` and `Catalog.Track` are gone: use `{ name: string }`.
`Catalog.u8Schema`, `u53Schema`, `nonzeroU53Schema`, `hexSchema`, and `RelativeBroadcastSchema` are no longer exported. `u8()`, `u53()`, `U8`, `U53`, `Hex`, and `RelativeBroadcast` remain.
`Container.Loc` is hang's own module instead of a re-export of `@moq/loc`: `Loc.Producer` and `Loc.Source` are gone. `Loc.Format` decodes a track to `Container.Frame`; for the wire alone, `Loc.encode(frame)` and `Loc.decode(bytes)` handle one `Loc.Frame` (raw timestamp in its timescale), so write LOC with `Loc.encode` onto a `@moq/net` track ([#10683](https://github.com/moq-dev/moq/pull/10683) folded `@moq/loc` in).

### Disposition

- Covered by `## Unreleased` (with the corrections above): #4034, #4141, #4826, #4915, #4917, #5288, #5311, #5715, #5720, #5806, #5942, #6142, #6219, #6624, #6783, #6827, #7311, #7597, #7652, #7681, #7729, #8977
- Covered by its PR's Impact: #8907, #9553
- Covered by the Missing notes above: #5706, #6517, #6750, #7035, #8295, #8395, #8920, #9924, #7046
- No note needed: #7489, #7943, #8088, #8951, #8956, #8960, #8984, #9196, #9720, #9807, #6937 (remove or rename API or catalog fields no release had: `EpochSchema`/`InstanceSchema`/`IdentitySchema`, `contributions`, `Catalog.Audio.*` namespaces, `DEFAULT_MAX_BUFFER`, `Health`, video `warmup`, `playhead`, `wait`, HLS records); #5543, #6453, #7222, #8263, #8588, #9150, #9316, #9409, #7864 (additive exports or optional fields); #5815, #7498, #9264 (behavior or schema internals only; parsed shapes unchanged); #6477, #6906 (tooling and docs); #4032, #4968, #5070, #5099, #6054, #6222, #6274, #6751, #6795, #6978, #7036, #7037, #7077, #7736, #7806, #7836, #7942, #8078, #8266, #8296, #8298, #8366, #8434, #8638, #8671, #8929, #8938, #9027, #9054, #9265, #9490, #9529, #9719, #9794, #9848, #9967 (only updated callers or internals; no @moq/hang public surface change)

## rs/moq-json (moq-json 0.5.22 -> 0.22)

### Corrections to `## Unreleased`

- "Async wrappers are opt-in": 0.5.22 had only consumer `next`; `latest`, `info` ([#9924](https://github.com/moq-dev/moq/pull/9924)), and producer `refresh` are new, and the closing sentence about framing and other APIs no longer holds (compression moved to the track). Replace with:
  > Enable the `async` Cargo feature to keep awaiting the consumers' `next`: `moq-json = { version = "...", features = ["async"] }`. This also applies with `default-features = false`.
  > The feature is off by default; `poll_next` stays available without it, as do the new `poll_latest`, `poll_info`, and producer `poll_refresh`, whose `latest`, `info`, and `refresh` wrappers need the feature too.
  > The generated consumer wrappers no longer require `T: Unpin`.
- "Snapshot consumers subscribe themselves at a zero delay ([#7736](https://github.com/moq-dev/moq/pull/7736))": [#8907](https://github.com/moq-dev/moq/pull/8907) added `Config::delay`, so the delay is no longer fixed at zero and a playhead reader has a supported path; [#9924](https://github.com/moq-dev/moq/pull/9924) added `info()`. Replace heading and body with:
  > ### Snapshot consumers subscribe themselves ([#7736](https://github.com/moq-dev/moq/pull/7736), [#8907](https://github.com/moq-dev/moq/pull/8907))
  >
  > `snapshot::Consumer::new` takes the track, a `moq_net::track::Consumer`, instead of a `track::Subscriber`, and subscribes to it itself as a live join at `Config::delay` (default zero) and `Config::priority` (default 0), with default preferences otherwise.
  > Pass `broadcast.track(name)?` rather than `broadcast.track(name)?.subscribe(..).await?`, or `producer.consume()` for an in-process `track::Producer`.
  > A refused or failed subscription surfaces from the first read, or from `info()` (`poll_info`), which returns the track's `moq_net::track::Info` once the subscription resolves.
  > No handle to that subscription leaves the consumer, so its ranges and order can no longer be set.
  >
  > `next()` yields each state in order, skipping every group a newer one supersedes, and `latest()` skips to the newest without waiting for a lower group the track still owes.
  > A reader that trails a playhead sets `Config::delay` to how far behind the live edge it reads, which keeps superseded groups within it deliverable as far as the track's `max_age` allows.
  > To replay a snapshot track's whole history, read its groups yourself and feed them to a `snapshot::Decoder`, or publish a `stream` track when every state must survive, or a `window` track for a bounded recent history.
- "Compression moves to the track": omits `stream::Encoder::reset` (removed by [#6993](https://github.com/moq-dev/moq/pull/6993)); `moq_net::track::Info` is `#[non_exhaustive]`, so "set `compression:` on the Info" must be the builder; the window consumer config is `window::consumer::Config` since [#8938](https://github.com/moq-dev/moq/pull/8938); and it does not say old self-compressed frames stop reading. Replace with:
  > `Compression`, every `Config::compression` field, the `with_compression` setters, `Error::Flate`, `Error::Desync`, `stream::Encoder::reset`, and `stream::Decoder::reset` are gone, along with the moq-flate dependency.
  > Frames are plain JSON: create the track with `moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate)`, and moq-net compresses each group on the wire and hands every reader plain frames.
  > Drop the `compression` field from your producer and consumer configs and delete `reset` calls: a consumer reads a compressed track with no setting of its own.
  > `stream::Config` and `window::consumer::Config` are now empty, kept for options to come; build them with `Default`.
  > Frames an older moq-json publisher compressed itself are not inflated for you, so move a track's publisher and its readers to this release together.
  > Every frame is charged its JSON size against the 32 MiB group budget, as a compressed one already was.
- "Groups roll on joiner demand": [#9054](https://github.com/moq-dev/moq/pull/9054) made `Info::refresh` a `track::Refresh` (so `Some(8)` no longer compiles) and made `Demand::wanted` a `bool`, so an `Encoder` user can no longer compare it with a group; [#8938](https://github.com/moq-dev/moq/pull/8938) renamed `window::ProducerConfig` to `window::Config`. Replace with:
  > `snapshot::Config::delta_ratio` and `window::ProducerConfig::op_ratio`, with `with_delta_ratio` and `with_op_ratio`, are replaced by `snapshot::Config::deltas` and `window::Config::ops` (both default `true`, set with `with_deltas` and `with_ops`).
  > Set `deltas: false` where you set `delta_ratio = 0`, and `ops: false` where you set `op_ratio = 0`.
  > A group no longer rolls on a byte ratio: create the track with a refresh ratio, `Info::default().with_refresh(moq_net::track::Refresh::default().with_ratio(8))` (8 matches the old default), and drive the snapshot or window `Producer::refresh` (or `poll_refresh`) beside your edits, so a joiner past the ratio gets the value or window restated in a new group.
  > Without a refresh ratio or interval, a group rolls only when it outgrows its size cap.
  > An `Encoder` user restates with `Encoder::snapshot()` each time the track's `Demand::refresh` (`poll_refresh`) resolves.
  >
  > `Encoder::value` (and so `Producer::modify`/`mutate`) now holds the last committed value: a rejected publish no longer carries into the next edit, so retry the edit yourself if you still want it.
- "Consumers return `Timed<T>` (#5677)": [#8638](https://github.com/moq-dev/moq/pull/8638) replaced `moq_net::Timed` with `moq_json::Timed`, whose `at` is a required `Timestamp`, never `None`. Replace heading and body with:
  > ### Consumers return `Timed<T>` ([#5677](https://github.com/moq-dev/moq/pull/5677), [#8638](https://github.com/moq-dev/moq/pull/8638))
  >
  > Snapshot, stream, and window `next` / `poll_next` return `moq_json::Timed<T>` instead of the bare value: read `.value` for the value and `.at` for the frame's `moq_net::Timestamp`, which on a scale-less track is `Timestamp::unscaled` at the group's key.
  > A window event's `.value` is the `Event` that `next` used to return; a record restated by a group header carries the header frame's time.
  > Snapshot `next` now yields each state in order, skipping every group a newer one supersedes (see the entry above); call `latest` / `poll_latest` for the old collapse-to-newest read.
- "Duplicate keys are refused": 0.5.22 already refused a repeated key in a snapshot delta, and kept the last copy everywhere else. Replace the first sentence with:
  > Every decoder refuses a frame in which a JSON object repeats a key with `Error::DuplicateKey`, where a snapshot delta used to fail with `Error::Json` and every other frame kept the last copy.
- "Demand is read through `demand()`": `Demand::is_used` does not exist ([#7036](https://github.com/moq-dev/moq/pull/7036)), and #7036's own suggested fix, `.wanted().is_some()`, was overturned by [#9054](https://github.com/moq-dev/moq/pull/9054) (`wanted()` returns `bool`). Replace with:
  > Call `producer.demand().wanted()`, a `bool`, instead of `producer.is_used()`. Hold the `Demand` and await `wanted_changed()` (`poll_wanted_changed`) to follow it.
- "Timestamps are explicit": describes an intermediate form (`Timed::from(&value).at(timestamp)`, `at: None` untimed) that [#8638](https://github.com/moq-dev/moq/pull/8638) and [#8938](https://github.com/moq-dev/moq/pull/8938) replaced; `moq_net::Timed` and `Timestamp::now()` are gone. Replace heading and body with:
  > ### Writes take a value and a timestamp ([#8938](https://github.com/moq-dev/moq/pull/8938))
  >
  > Snapshot `update(&value, at)`, `mutate(f, at)`, and `modify(at)`, stream `append(&value, at)`, and window `push(&value, at)` and `pop(count, at)` take a required `moq_net::Timestamp`, where `update` and `append` took `impl Into<moq_net::Timed<&T>>` and the rest took no time.
  > Nothing is stamped for you any more: replace `update(&value)` with `update(&value, at)`, and `update(Timed::from(&value).at(at))` with `update(&value, at)`.
  > `at` must suit the track. `Info::default()` now creates a scale-less track, which takes `Timestamp::unscaled(key)`; to keep stamping capture times, create the track with `.with_timescale(moq_net::Timescale::MILLI)` and pass times from your own clock. A mismatch is refused with `Error::Net(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))` before anything is written.
  > Timestamps must not go backwards: a write that opens a group (a snapshot, or a window header) must start past every group the track holds, and a frame older than the one before it in its group is refused.

### Missing notes

#### Finishing a producer returns a `Finished` handle ([#8395](https://github.com/moq-dev/moq/pull/8395))

`snapshot::Producer::finish`, `stream::Producer::finish`, and `window::Producer::finish` take `self` and return `Result<Finished<T>>`, where they took `&mut self` and returned `Result<()>`.
Keep the `Finished` to read the ended track (`consume()`, `demand()`, and for a window `window()` and `range()`); drop it otherwise.

### Auto-trait changes

- `stream::{Consumer, Decoder}` and `window::{Consumer, Decoder, Group}` lost `Sync` and `RefUnwindSafe`: [#5941](https://github.com/moq-dev/moq/pull/5941) added a `check: RefCell<crate::strict::Scratch>` field to `stream::Decoder` and `window::Decoder` (the consumers own a decoder, and `window::Group` borrows one `&mut`). Accidental: every path that uses it (`stream::Decoder::decode`, `window::Group::decode`) already takes `&mut self`, so a plain `Scratch` passed as `&mut` would do. The snapshot types were already `!Sync` in 0.5.22 (their decoder held a `RefCell` then too). [#10183](https://github.com/moq-dev/moq/pull/10183) restored both traits by holding a plain `Scratch` passed as `&mut`, which also makes `snapshot::{Consumer, Decoder}` `Sync` (a gain, no note); no note ships.

### Disposition

- Covered by `## Unreleased` (with the corrections above): [#7607](https://github.com/moq-dev/moq/pull/7607), [#7736](https://github.com/moq-dev/moq/pull/7736), [#8907](https://github.com/moq-dev/moq/pull/8907), [#7046](https://github.com/moq-dev/moq/pull/7046), [#6993](https://github.com/moq-dev/moq/pull/6993), [#6054](https://github.com/moq-dev/moq/pull/6054), [#9054](https://github.com/moq-dev/moq/pull/9054), [#5677](https://github.com/moq-dev/moq/pull/5677), [#6274](https://github.com/moq-dev/moq/pull/6274), [#8638](https://github.com/moq-dev/moq/pull/8638), [#5941](https://github.com/moq-dev/moq/pull/5941), [#5806](https://github.com/moq-dev/moq/pull/5806), [#7036](https://github.com/moq-dev/moq/pull/7036), 8c62e88b27 (demand through `demand()`), [#5560](https://github.com/moq-dev/moq/pull/5560), [#5083](https://github.com/moq-dev/moq/pull/5083)
- Covered by its PR's Impact: [#8938](https://github.com/moq-dev/moq/pull/8938) (`window::Config`, `window::consumer::Config`), [#9924](https://github.com/moq-dev/moq/pull/9924) (`checkpoint_records: Option<NonZeroUsize>`), [#8298](https://github.com/moq-dev/moq/pull/8298) (`diff`, `Diff` private), [#9847](https://github.com/moq-dev/moq/pull/9847) (snapshot and window readers read past a failed group), [#9794](https://github.com/moq-dev/moq/pull/9794) (an edit older than the newest is refused), [#7614](https://github.com/moq-dev/moq/pull/7614) (a mismatched timestamp is refused before encoding)
- Covered by the Missing notes above: [#8395](https://github.com/moq-dev/moq/pull/8395)
- No note needed: [#8906](https://github.com/moq-dev/moq/pull/8906) and [#9550](https://github.com/moq-dev/moq/pull/9550) (`abort_unwanted` added and removed after 0.5.22, net nothing; drop #9550's moq-json mention), [#9967](https://github.com/moq-dev/moq/pull/9967) (internal writes), [#9848](https://github.com/moq-dev/moq/pull/9848) (internal; the start rule is in "Writes take a value and a timestamp"), [#9719](https://github.com/moq-dev/moq/pull/9719), [#9529](https://github.com/moq-dev/moq/pull/9529) (stream consumer reads oldest first; behavior fix), [#9490](https://github.com/moq-dev/moq/pull/9490), [#9409](https://github.com/moq-dev/moq/pull/9409), [#9316](https://github.com/moq-dev/moq/pull/9316), [#9130](https://github.com/moq-dev/moq/pull/9130), [#8910](https://github.com/moq-dev/moq/pull/8910), [#8961](https://github.com/moq-dev/moq/pull/8961), [#8276](https://github.com/moq-dev/moq/pull/8276), [#8266](https://github.com/moq-dev/moq/pull/8266), [#7729](https://github.com/moq-dev/moq/pull/7729), [#7752](https://github.com/moq-dev/moq/pull/7752), [#7702](https://github.com/moq-dev/moq/pull/7702), [#7597](https://github.com/moq-dev/moq/pull/7597), [#7403](https://github.com/moq-dev/moq/pull/7403), [#7349](https://github.com/moq-dev/moq/pull/7349), [#6750](https://github.com/moq-dev/moq/pull/6750), [#6171](https://github.com/moq-dev/moq/pull/6171), [#6138](https://github.com/moq-dev/moq/pull/6138), [#6440](https://github.com/moq-dev/moq/pull/6440), [#6020](https://github.com/moq-dev/moq/pull/6020), [#5930](https://github.com/moq-dev/moq/pull/5930), [#5725](https://github.com/moq-dev/moq/pull/5725), [#4822](https://github.com/moq-dev/moq/pull/4822), [#4917](https://github.com/moq-dev/moq/pull/4917) (moq-net changes; moq-json only updated callers, tests, or internals), [#8756](https://github.com/moq-dev/moq/pull/8756) (examples only), [#8392](https://github.com/moq-dev/moq/pull/8392) (feature-gated test support), [#6740](https://github.com/moq-dev/moq/pull/6740) (additive `abort`), [#6517](https://github.com/moq-dev/moq/pull/6517) and [#4034](https://github.com/moq-dev/moq/pull/4034) (`window::Checkpoint` added and removed after 0.5.22; window `cut`/`reset` additive), [#4032](https://github.com/moq-dev/moq/pull/4032) (version bump)

## js/json (@moq/json 0.4.3 -> 0.22)

### Corrections to `## Unreleased`

- "Snapshot consumers subscribe themselves at a zero delay ([#7736](https://github.com/moq-dev/moq/pull/7736))": [#8907](https://github.com/moq-dev/moq/pull/8907) added a `delay` option, so the delay is no longer fixed at zero. Replace heading and body with:
  > ### Snapshot consumers subscribe themselves ([#7736](https://github.com/moq-dev/moq/pull/7736), [#8907](https://github.com/moq-dev/moq/pull/8907))
  >
  > `Snapshot.Consumer`'s `track` option is the track itself, a `Track.Consumer` (`broadcast.track(name)`) or an in-process `Track.Producer`, instead of a `Track.Subscriber`. The consumer subscribes to it as a live join at its new `delay` option (a `@moq/clock` `Duration`, default zero) and `priority` option (default 0), with default options otherwise.
  > Call the consumer's new `close()` to end that subscription, where you closed your subscriber before.
  > No handle to the subscription leaves the consumer, so its ranges and order can no longer be set.
  >
  > `next()` yields each state in order, skipping every group a newer one supersedes, and `latest()` skips to the newest without waiting for a lower group the track still owes.
  > A reader that trails a playhead sets `delay` to how far behind the live edge it reads, which keeps superseded groups within it deliverable as far as the track's `maxAge` allows.
  > To replay a snapshot track's whole history, read its groups yourself and feed them to a `Snapshot.Decoder`, or publish a `Stream` track when every state must survive, or a `Window` track for a bounded recent history.
- "Compression moves to the track": `Window.DecoderConfig` never shipped (0.4.3 had `Window.ConsumerConfig`, renamed `Window.Consumer.Config` by [#8938](https://github.com/moq-dev/moq/pull/8938)); `Group.MAX_GROUP_CACHE_BYTES` was removed by [#7411](https://github.com/moq-dev/moq/pull/7411), which also removed `Stream.Encoder.reset`; and it does not say old self-compressed frames stop reading. Replace with:
  > The `Compression` type, every `compression` option, `Desync`, `Stream.Encoder.reset`, and `Stream.Decoder.reset` are gone, along with the `@moq/flate` dependency.
  > Frames are plain JSON: create the track with `compression: "deflate"` instead (`broadcast.createTrack(name, { compression: "deflate" })`), and `@moq/net` compresses each group on the wire and hands every reader plain frames.
  > Drop `compression` from producer, consumer, and decoder options, and delete `reset()` calls. A consumer reads a compressed track with no option of its own.
  > Frames an older `@moq/json` publisher compressed itself are not inflated for you, so move a track's publisher and its readers to this release together.
  > Every frame is charged its JSON size against the group's byte budget, as a compressed one already was.
- "Groups roll on joiner demand": [#9054](https://github.com/moq-dev/moq/pull/9054) made the track's `refresh` an object (`refresh: 8` no longer type-checks) and `Demand.wanted` a `Getter<boolean>`, so an `Encoder` user can no longer compare it with a group. Replace with:
  > `Snapshot` `deltaRatio` and `Window` `opRatio` are replaced by `deltas` and `ops` booleans (both default `true`).
  > Pass `deltas: false` where you passed `deltaRatio: 0`, and `ops: false` where you passed `opRatio: 0`.
  > A group no longer rolls on a byte ratio: create the track with a refresh ratio, `refresh: { ratio: 8 }` (8 matches the old default), and the producer restates the value or window in a new group when a joiner asks.
  > Without a refresh ratio or interval, a group rolls only when it outgrows its size cap.
  > An `Encoder` user restates with `encoder.snapshot()` when the track's `demand().refresh` turns true.
  >
  > `encoder.value` (and so `producer.mutate()`) now holds the last committed value: a rejected publish no longer carries into the next edit, so retry the edit yourself if you still want it.
- "Consumers return `Timed` values (#5099)": since [#8638](https://github.com/moq-dev/moq/pull/8638), `at` is always present. Replace the first sentence with:
  > The snapshot, stream, and window consumers' `next()` and async iterator yield `@moq/net`'s `Timed<T>`, `{ value, at }`, where `at` is the frame's `Time.Timestamp`: `Time.Timestamp.unscaled` at the group's key on a scale-less track.
- "Producers never invent a timestamp (#5070)": describes an intermediate `Timed<T>` argument that [#8938](https://github.com/moq-dev/moq/pull/8938) replaced with `(value, at)`; `at` is now required everywhere, and [#4968](https://github.com/moq-dev/moq/pull/4968)/[#8638](https://github.com/moq-dev/moq/pull/8638) made `createTrack(name)` scale-less. Replace heading and body with:
  > ### Writes take a value and a timestamp ([#5070](https://github.com/moq-dev/moq/pull/5070), [#8938](https://github.com/moq-dev/moq/pull/8938))
  >
  > `Snapshot.Producer.update(value, at)` and `mutate(fn, at)`, `Stream.Producer.append(value, at)`, and `Window.Producer.push(value, at)` and `pop(count, at)` take a required `Time.Timestamp`, where `update` and `append` defaulted it to `Time.Timestamp.now()` and the rest stamped the current time.
  > `at` must suit the track. A track from `createTrack(name)` is now scale-less and takes `Time.Timestamp.unscaled(key)`. To keep stamping wall time, create it with `timescale: Time.Timescale.MILLI` and pass `next(track, Time.Timestamp.now())`, `@moq/json`'s helper that moves a stamp tying the newest group's start one unit past it.
  > Timestamps must not go backwards: a write that opens a group must start past every group the track holds, and a frame older than the one before it in its group is refused.

### Missing notes

#### Schemas are any `{ parse }` validator ([#7601](https://github.com/moq-dev/moq/pull/7601), [#10695](https://github.com/moq-dev/moq/pull/10695))

`@moq/json` peer-depends on neither `@zod/mini` nor `zod`: a `schema` option is a `Schema<T>`, any object with `parse(value: unknown): T`.
Zod schemas still fit unchanged; drop `@zod/mini` and `zod` if nothing else of yours uses them.

### Disposition

- Covered by `## Unreleased` (with the corrections above): [#7736](https://github.com/moq-dev/moq/pull/7736), [#8907](https://github.com/moq-dev/moq/pull/8907), [#7046](https://github.com/moq-dev/moq/pull/7046), [#7411](https://github.com/moq-dev/moq/pull/7411), [#6054](https://github.com/moq-dev/moq/pull/6054), [#9054](https://github.com/moq-dev/moq/pull/9054), [#5941](https://github.com/moq-dev/moq/pull/5941), [#5099](https://github.com/moq-dev/moq/pull/5099), [#6274](https://github.com/moq-dev/moq/pull/6274), [#5070](https://github.com/moq-dev/moq/pull/5070), [#8638](https://github.com/moq-dev/moq/pull/8638), [#9027](https://github.com/moq-dev/moq/pull/9027), [#4968](https://github.com/moq-dev/moq/pull/4968)
- Covered by its PR's Impact: [#8938](https://github.com/moq-dev/moq/pull/8938) (`Window.Producer.Config`, `Window.Consumer.Config`), [#9924](https://github.com/moq-dev/moq/pull/9924) (`diff`, `merge`, `Diff` unexported), [#9847](https://github.com/moq-dev/moq/pull/9847) (readers read past a failed group), [#9794](https://github.com/moq-dev/moq/pull/9794) (an edit older than the newest is refused)
- No note needed: [#9848](https://github.com/moq-dev/moq/pull/9848), [#9719](https://github.com/moq-dev/moq/pull/9719), [#9529](https://github.com/moq-dev/moq/pull/9529), [#9409](https://github.com/moq-dev/moq/pull/9409), [#9316](https://github.com/moq-dev/moq/pull/9316), [#8266](https://github.com/moq-dev/moq/pull/8266), [#8295](https://github.com/moq-dev/moq/pull/8295), [#7729](https://github.com/moq-dev/moq/pull/7729), [#7681](https://github.com/moq-dev/moq/pull/7681), [#7597](https://github.com/moq-dev/moq/pull/7597), [#7077](https://github.com/moq-dev/moq/pull/7077), [#6750](https://github.com/moq-dev/moq/pull/6750), [#6138](https://github.com/moq-dev/moq/pull/6138), [#5725](https://github.com/moq-dev/moq/pull/5725), [#5706](https://github.com/moq-dev/moq/pull/5706), [#4917](https://github.com/moq-dev/moq/pull/4917), [#4708](https://github.com/moq-dev/moq/pull/4708) (`@moq/net` changes; `@moq/json` only updated internals or tests), [#7036](https://github.com/moq-dev/moq/pull/7036) (only `@internal` JS items), [#7846](https://github.com/moq-dev/moq/pull/7846) (no `@moq/json` change), [#9376](https://github.com/moq-dev/moq/pull/9376) (docs only in `@moq/json`), [#8395](https://github.com/moq-dev/moq/pull/8395) (`finish()` returns a handle where it returned `void`; callers compile unchanged), [#4034](https://github.com/moq-dev/moq/pull/4034) (additive `Window` `cut`/`reset`), [#8671](https://github.com/moq-dev/moq/pull/8671) (bundle size), [#8078](https://github.com/moq-dev/moq/pull/8078) (test config), [#6906](https://github.com/moq-dev/moq/pull/6906) (docs), [#6477](https://github.com/moq-dev/moq/pull/6477) (CI), [#4032](https://github.com/moq-dev/moq/pull/4032) (version bump)

## rs/moq-flate (moq-flate 0.2.0, retired)

### Missing notes

#### moq-flate is retired ([#7046](https://github.com/moq-dev/moq/pull/7046))

moq-flate 0.2 is the last release: compression is a property of a moq-net track.
Where you ran a track's frames through `moq_flate::Encoder` and `Decoder` yourself, create the track with `moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate)` and write and read plain payloads. moq-net compresses each group on the wire as one DEFLATE stream (draft-lcurley-moq-flate) and hands every reader inflated frames, including readers on sessions that do not negotiate compression.
Readers no longer inflate, so frames a publisher compressed itself read as compressed bytes: move a track's publisher and readers together, or publish under a new track name.
moq-net exposes no standalone codec; to compress outside a track, depend on a DEFLATE crate such as `flate2` and sync-flush each frame.

### Disposition

- Covered by the Missing notes above: [#7046](https://github.com/moq-dev/moq/pull/7046)
- No note needed (API added to the crate on `main` after 0.2.0 and deleted with it): [#6750](https://github.com/moq-dev/moq/pull/6750), [#6740](https://github.com/moq-dev/moq/pull/6740), [#6171](https://github.com/moq-dev/moq/pull/6171), [#6138](https://github.com/moq-dev/moq/pull/6138), [#6020](https://github.com/moq-dev/moq/pull/6020), [#5677](https://github.com/moq-dev/moq/pull/5677), [#5930](https://github.com/moq-dev/moq/pull/5930), [#5725](https://github.com/moq-dev/moq/pull/5725), [#5560](https://github.com/moq-dev/moq/pull/5560), [#5083](https://github.com/moq-dev/moq/pull/5083), [#4822](https://github.com/moq-dev/moq/pull/4822), [#4917](https://github.com/moq-dev/moq/pull/4917), 8c62e88b27, 677d0953b2 (moq-binary folded in)

## js/flate (@moq/flate 0.1.4, retired)

### Missing notes

#### @moq/flate is retired ([#7046](https://github.com/moq-dev/moq/pull/7046))

`@moq/flate` 0.1 is the last release: compression is a property of a `@moq/net` track.
Where you ran a track's frames through `Encoder` and `Decoder` yourself, create the track with `broadcast.createTrack(name, { compression: "deflate" })` and write and read plain payloads. `@moq/net` compresses each group on the wire and hands every reader inflated frames.
Readers no longer inflate, so frames a publisher compressed itself read as compressed bytes: move a track's publisher and readers together, or publish under a new track name.
`@moq/net` exposes no standalone codec; to compress outside a track, use a DEFLATE library.

### Disposition

- Covered by the Missing notes above: [#7046](https://github.com/moq-dev/moq/pull/7046)
- No note needed (API added to the package on `main` after 0.1.4 and deleted with it, or tooling): [#6906](https://github.com/moq-dev/moq/pull/6906), [#6750](https://github.com/moq-dev/moq/pull/6750), [#6477](https://github.com/moq-dev/moq/pull/6477), [#6138](https://github.com/moq-dev/moq/pull/6138), [#5725](https://github.com/moq-dev/moq/pull/5725), [#5706](https://github.com/moq-dev/moq/pull/5706), [#5099](https://github.com/moq-dev/moq/pull/5099), [#5070](https://github.com/moq-dev/moq/pull/5070), [#4968](https://github.com/moq-dev/moq/pull/4968), [#4917](https://github.com/moq-dev/moq/pull/4917), [#4708](https://github.com/moq-dev/moq/pull/4708), 677d0953b2 (`@moq/binary` folded in)

## rs/moq-binary (moq-binary 0.1.24, retired)

### Missing notes

#### moq-binary is retired ([#7046](https://github.com/moq-dev/moq/pull/7046))

moq-binary 0.1 is the last release: an opaque payload is an ordinary moq-net track. Create it with `moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)` (or leave it scale-less), adding `.with_compression(moq_net::track::Compression::Deflate)` where you set `Compression::Deflate`.

- `snapshot::Producer::update(payload)`: `track.write_frame(moq_net::frame::Frame::new(at, payload))?`, one group per value.
- `stream::Producer::append(payload)`: open the log's one group with `let mut group = track.append_group(Frame::new(at, first))?`, add each later payload with `group.write_frame(Frame::new(at, payload))?`, and end it with `group.finish()?` and `track.finish()?`.
- `at` is required where moq-binary stamped the current time: a capture time on a timed track, or `Timestamp::unscaled(key)` on a scale-less one. Each group must start past the one before it.
- `is_used()`: `track.demand().wanted()`.
- The consumers: subscribe to the track and read frames in order (`subscriber.ordered()`, then `next_group` and `group::Consumer::read_frame`, with moq-net's `async` feature). A snapshot reader wants only the newest group; a stream reader that sees a second group has lost records, which `Error::Rolled` used to report.

Readers no longer inflate, so move a track's publisher and readers together.

### Disposition

- Covered by the Missing notes above: 677d0953b2 (folded into moq-flate on `main`, then deleted by [#7046](https://github.com/moq-dev/moq/pull/7046))
- No note needed: [#4032](https://github.com/moq-dev/moq/pull/4032) (version bump)

## js/binary (@moq/binary 0.2.2, retired)

### Missing notes

#### @moq/binary is retired ([#7046](https://github.com/moq-dev/moq/pull/7046))

`@moq/binary` 0.2 is the last release: an opaque payload is an ordinary `@moq/net` track. Create it with `broadcast.createTrack(name, { timescale: Time.Timescale.MILLI, compression: "deflate" })`, dropping `compression` where you used `"none"`.

- `Snapshot.Producer.update(payload, at)`: `track.writeFrame({ payload, timestamp: at })`, one group per value.
- `Stream.Producer.append(payload, at)`: open the log's one group with `const group = track.appendGroup({ payload, timestamp: at })`, add later payloads with `group.writeFrame({ payload, timestamp: at })`, and end it with `group.finish()` and `track.finish()`.
- `at` is required where it defaulted to `Time.Timestamp.now()`, and each group must start past the one before it: `next(track, at)` from `@moq/json` moves a tying stamp one unit past. A scale-less track (no `timescale`) takes `Time.Timestamp.unscaled(key)`.
- The consumers: `track.subscribe().ordered()`, then `readFrame()`, which yields each frame with its `group`. A snapshot reader keeps the newest group's frame; a stream reader that sees a second group has lost records, which `Rolled` used to report.

Readers no longer inflate, so move a track's publisher and readers together.

### Disposition

- Covered by the Missing notes above: 677d0953b2 (folded into `@moq/flate` on `main`, then deleted by [#7046](https://github.com/moq-dev/moq/pull/7046))
- No note needed: [#4032](https://github.com/moq-dev/moq/pull/4032) (version bump)

## rs/moq-loc (moq-loc 0.2.33, retired into moq-mux)

[#10683](https://github.com/moq-dev/moq/pull/10683) folds the crate into `moq-mux` as `moq_mux::container::loc` and never publishes it at `0.22`, so the cut writes these notes into `rs/moq-mux`'s guide instead, with `moq_loc::` read as `moq_mux::container::loc::` and the `Frame { .. }` literal as `Frame::new(timestamp, payload)`, since `Frame` is `#[non_exhaustive]`; [#10683](https://github.com/moq-dev/moq/pull/10683)'s Impact section has the note.

### Missing notes

#### `encode` takes a `Frame` ([#9924](https://github.com/moq-dev/moq/pull/9924))

`encode(timestamp, &payload)` is `encode(&Frame { timestamp, timescale: None, payload })`, and writes a 0x08 Timescale property before the timestamp when `timescale` is set.
`Frame::timescale` is `Option<moq_net::Timescale>` instead of `Option<u64>`: read the raw value with `.as_u64()`, and build one with `moq_net::Timescale::new(scale)?`.

```rust
// Before
let bytes = moq_loc::encode(timestamp, &payload)?;
// After
let bytes = moq_loc::encode(&moq_loc::Frame { timestamp, timescale: None, payload })?;
```

### Disposition

- Covered by `## Unreleased`: none (the section is empty).
- Covered by the Missing notes above: #9924
- No note needed: #4437 (internal varint codec swap; `Error` and `decode` unchanged), #4032 (version bump only)

## js/loc (@moq/loc 0.2.4, retired into @moq/hang)

[#10683](https://github.com/moq-dev/moq/pull/10683) folds the package into `@moq/hang/container` as `Loc` (`Frame`, `encode`, and `decode` beside `Format`) and never publishes it at `0.22`, so the cut writes these notes into `js/hang`'s guide instead, with `@moq/loc` read as `Container.Loc`; [#10683](https://github.com/moq-dev/moq/pull/10683)'s Impact section has the note.

### Corrections to `## Unreleased`

- "Timestamps are `@moq/clock` units (#5706)": overturned by [#8295](https://github.com/moq-dev/moq/pull/8295) (`Duration`) and then [#9924](https://github.com/moq-dev/moq/pull/9924), which made `Frame.timestamp` a raw `number` in the frame's timescale. Drop; the Missing note below replaces it.

### Missing notes

#### `@moq/loc` is the LOC wire codec only ([#6517](https://github.com/moq-dev/moq/pull/6517), [#9924](https://github.com/moq-dev/moq/pull/9924))

`Format`, `Producer`, and `Source` are gone. The package exports `decode(bytes)` and `encode(frame)` over `Frame { timestamp: number; timescale?: Time.Timescale; payload: Uint8Array }`.

- `Frame.timestamp` is the raw property value in units of `timescale`, or of the catalog's default (microseconds for LOC) when `timescale` is absent, not a `Time.Micro`. `decode` no longer rescales it, and `Frame.keyframe` is gone.
- `decode(bytes)` returns one `Frame` instead of an array, and throws on a malformed frame or one without a timestamp.
- `encode(frame)` writes the 0x08 Timescale property when `timescale` is set, and throws a `RangeError` for a timestamp that is not a nonnegative safe integer.
- To decode a LOC track into media frames, use `@moq/hang`'s `new Container.Loc.Format(kind)`, which keeps the old `Format`'s `decode` and `end`, with `@moq/clock` `Duration` timestamps.
- To publish, replace `Producer.encode(payload, micros, keyframe)` by writing frames yourself: start a group with `track.appendGroup(frame)` on a keyframe, and `group.writeFrame(frame)` otherwise, where `frame` is `{ payload: Loc.encode({ timestamp: micros, payload }), timestamp: Time.Timestamp.fromMicros(micros) }`. Finish the open group with `group.finish()` before the next keyframe.

### Disposition

- Covered by `## Unreleased`: none
- Covered by the Missing notes above: #9924, #6517, #8295, #5706
- No note needed: #5815 (`Format` decodes a data track's empty object as no frame; `Format` itself is gone, its behavior lives in `@moq/hang`'s `Container.Loc.Format`), #8078 (test config), #6906 (docs), #6477 (CI)

## rs/moq-msf (moq-msf 0.5.2 -> 0.22)

### Corrections to `## Unreleased`

- "`Track::init_data` shares referenced payloads": correct, but add the PR link to the heading: `([#7949](https://github.com/moq-dev/moq/pull/7949))`.

### Missing notes

#### `Packaging` gains `Raw` and `Cts` ([#9553](https://github.com/moq-dev/moq/pull/9553))

`Packaging` has two new variants, `Raw` (`"raw"`) and `Cts` (`"cts"`), so match them where you matched `Unknown`. `Packaging`, `Role`, and `hang::catalog::Container` are `#[non_exhaustive]`: add a wildcard arm (`_ =>`) to each exhaustive `match`.
Those strings used to parse as `Packaging::Unknown("raw")` and `Unknown("cts")`: match the new variants where you matched those.

### Disposition

- Covered by `## Unreleased`: #7949, #4915
- Covered by the Missing notes above: #9553
- No note needed: #7860 (JS only; Rust behavior unchanged, fixture shared), #4032 (`Track::delay` is in 0.5.2 already, and `Track` is `#[non_exhaustive]`)

## js/msf (@moq/msf 0.3.1 -> 0.22)

### Corrections to `## Unreleased`

- "`CatalogSchema` keeps prototype-named extension members": correct, but add the PR link to the heading: `([#7860](https://github.com/moq-dev/moq/pull/7860))`.

### Missing notes

#### `decode` and `encode` refuse a malformed catalog ([#6773](https://github.com/moq-dev/moq/pull/6773), [#6863](https://github.com/moq-dev/moq/pull/6863))

`decode` now refuses what `moq-msf` refuses, where it used to leave `initData` unset or keep the last copy: an `initRef` naming a missing entry or a non-`inline` (such as `url`) entry, a track whose `initData` and `initRef` disagree, a repeated `initDataList` id, a JSON object repeating a key, malformed Unicode, and a negative `delay`.
It no longer logs the rejected catalog with `console.warn`; catch the error to log it yourself.
`encode` validates the catalog with `CatalogSchema` first and throws for one `decode` would refuse.
Fix any publisher that writes such a catalog, and resolve a `url` init entry yourself before handing the catalog to `decode`.

#### Schemas are `zod/mini` types ([#7601](https://github.com/moq-dev/moq/pull/7601))

The exported schemas are built from `zod/mini` instead of `@zod/mini`, and the `@zod/mini` dependency is gone. Compose them with `import * as z from "zod/mini"`.

### Disposition

- Covered by `## Unreleased`: #7860, #4915
- Covered by the Missing notes above: none of the input breaks (#6773, #6863, #7601 are unmarked)
- No note needed: #9553 (`PackagingSchema` already accepted any string; `"raw"` and `"cts"` only join the enum), #8078 (test config), #6906 (docs), #6477 (CI), #4032 (`delay` is in 0.3.1 already)

## rs/moq-archive (moq-archive 0.0.25 -> next 0.0.x)

### Corrections to `## Unreleased`

- "Recording format version 4 drops the datagram form ([#7752](https://github.com/moq-dev/moq/pull/7752))": wrong since [#8932](https://github.com/moq-dev/moq/pull/8932): `VERSION` is 2, `Error::Form` is gone, and no release had the datagram form. Drop; the replacement for the next entry covers it.
- "Recording format version 3 replaces version 1": wrong version and stale types since [#8932](https://github.com/moq-dev/moq/pull/8932) and [#9924](https://github.com/moq-dev/moq/pull/9924). Replace heading and body with:
  > ### Recording format version 2 replaces version 1 ([#8932](https://github.com/moq-dev/moq/pull/8932))
  >
  > Release wrote version 1. Start a new recording prefix and keep a version 1 reader to serve retained version 1 archives. Archives written by development builds of the earlier experimental layouts (versions 2 to 4) also need a fresh prefix.
  > Version 2 objects preserve declared group ends. Track `.info` remains at version 2 as binary objects evolve. Binary readers accept versions `2..=VERSION`, and `Error::Version` reports the rejected version.
  > `Info::version` is removed, and `Info` no longer implements `Serialize`/`Deserialize`: use `Info::encode`/`Info::decode`. `Info` is `#[non_exhaustive]`, so build it with `Info::new`.
  > `Info::priority` and `Info::new` take a signed `i8` priority, higher first, with 0 unset, rather than the moq-lite byte. Subtract 128 from an old byte to keep its wire priority.
  > `Info::timescale` is `Option<moq_net::Timescale>` instead of `u64`, and `Info::new(priority, timescale)` takes one: `Some(moq_net::Timescale::new(scale)?)` for a timed track, or `None` for an untimed one, whose frames store no timestamps.
- "Objects are keyed by timeline segment": describes items no release changed that way. Release 0.0.25 already had `Key::Segments` and `Store::get_segments`, `Error::Span` never shipped, and [#6517](https://github.com/moq-dev/moq/pull/6517) and [#6262](https://github.com/moq-dev/moq/pull/6262) then made the whole object API private. Drop; the Missing note below replaces it.

### Missing notes

#### Record with `Producer` and serve with `Consumer` ([#6160](https://github.com/moq-dev/moq/pull/6160), [#6262](https://github.com/moq-dev/moq/pull/6262), [#6517](https://github.com/moq-dev/moq/pull/6517))

The object-level API is gone: `Key`, the `segment` module (`Object`, `Group`, `Frame`, also re-exported at the root), the public `store` module with `store::list::{Query, Entry, Page}`, and every `Store` method but `new` and `prefix` (`inner`, `path`, `put_info`, `get_info`, `put_groups`, `get_groups`, `put_segments`, `get_segments`, `delete`, `list`, `list_paginated`). Name the store `moq_archive::Store`. The object layout is described in the crate docs and is not an API.
Record a broadcast with `Producer::new(store, broadcast, Default::default()).run().await?`, taking a `moq_net::broadcast::Consumer`: it subscribes every track, writes the objects, and resumes a prefix it already wrote. `producer::Config::with_dvr` deletes superseded objects.
Serve one with `Consumer::open(store, broadcast, Default::default()).await?`, taking a `moq_net::broadcast::Producer`: every stored track exists once it returns, so announce the broadcast, then `run().await?`, which serves older groups from the store on demand.
Keep your own `ObjectStore` handle to list or delete objects yourself.

```rust
let store = moq_archive::Store::new(object_store, "recordings/demo");
moq_archive::Producer::new(store, broadcast, Default::default()).run().await?;
```

#### `object_store` is not re-exported ([#8247](https://github.com/moq-dev/moq/pull/8247))

`moq_archive::object_store` is removed. Depend on `object_store` 0.14 and import it directly.

#### `Error` variants ([#6262](https://github.com/moq-dev/moq/pull/6262), [#6517](https://github.com/moq-dev/moq/pull/6517), [#9924](https://github.com/moq-dev/moq/pull/9924))

`Error::Bounds`, `Error::Directory`, and `Error::Pagination` are removed with the APIs that returned them.
`Error::Priority` carries `i8` priorities, and `Error::TimescaleMismatch` carries `Option<moq_net::Timescale>`.
`Error` no longer implements `PartialEq`/`Eq`: compare with `matches!`. `Moq(moq_net::Error)`, `Timing`, and `Source(String)` are new.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #8932, #6142, #5720, #7752 (its entry dropped: the format version 2 replacement supersedes it)
- Covered by the Missing notes above: #6160, #6262, #6517, #8247, #9924
- No note needed (moq-net or kio callers updated inside `Producer`/`Consumer`, which no release had, or internal): #9965, #9954, #9967, #9848, #8432, #9719, #9794, #9770, #9720, #9409, #9362, #9316, #9265, #9228, #9130, #9150, #8908, #8910, #8961, #8638, #8220, #8276, #7670, #8017, #7806, #7607, #7729, #7597, #7489, #7310, #7027, #7349, #7036, #6752, #6751, #6464, #6465, #6171, #6138, #6470, #6054, #6274, #5930, #5987, #5732, #5548, #4822 (`Error::Untimed` added and removed on main), #4917, #4437 (internal varint swap in `segment`, now private)
- No note needed (unreleased API added and removed on main): #5715 (timeline durations), #4034 (timeline archives, `Control`/`Reader`)
- No note needed (docs): #6624 (wrote the entries corrected above), #4032 (version bump)

## wire (hang catalog)

hang-04 is not a drop-in for a hang-03 peer. Upgrade publishers and readers together, or accept the losses below.

- **Wall clock**: a release publisher writes a root `clock`; a 0.22 reader ignores it. A 0.22 publisher writes `sync.clock`; a release reader ignores it. Either way the reader has no wall-clock mapping (latency display, wall-clock sync). No build writes both.
- **Archive and HLS**: 0.22 publishers write no root `archive` or record tracks, so a release HLS gateway or archive reader finds nothing to serve. A 0.22 HLS or DASH export needs `sync.interval`, which a release publisher never writes, so it lists no renditions for one. Upgrade publishers and HLS gateways together.
- **Disabled renditions**: release writes video `stalled: true`; 0.22 ignores it. 0.22 writes `enabled: false` on video and audio; a release reader ignores it and may select a disabled rendition.
- **Compressed catalog**: `catalog.json.z` is gone. A release reader configured for it (Rust `catalog::Consumer::compressed`, JS `Catalog.TRACK_COMPRESSED`, `@moq/watch` `catalog-format="hangz"`) finds no track; switch it to `catalog.json`. `catalog.json` is compressed in transport on moq-lite-07 only, and served inflated to older versions, so a release reader of `catalog.json` reads it.
- **Data track compression**: a release publisher's JSON or binary track with `"compression": "deflate"` keeps app-level DEFLATE frames that a 0.22 reader neither recognizes nor inflates. Move those publishers to track compression before upgrading readers.
- **`track` and entry `version`**: a 0.22 publisher whose entry names a track other than its ID writes `track` and `version: 4` on that entry. A release reader ignores both and subscribes to the ID, so don't publish a differing `track` while release readers remain. A 0.22 reader refuses a root `version` above 4 and skips an entry whose `version` is above 4.
- **Strict parsing**: a 0.22 reader refuses the whole catalog for a malformed rendition, a `null` or mistyped section, a repeated member, or one ID used for both video and audio, where release skipped or defaulted it. Release JS also accepted the legacy `{ track, config }` section forms and Rust read `displayRatioWidth`/`displayRatioHeight`; 0.22 refuses the former and ignores the latter. Fix such publishers before upgrading readers.
- **New container kinds**: a release reader sees `raw` and `cts` as unknown containers and skips the rendition; publish another container alongside for release readers.
- **Catalog timing**: a 0.22 catalog track is timed in milliseconds with a 30 s max age, and each frame's timestamp is when it takes effect. A release reader reads the newest as before.
- **Pre-release main builds**: catalogs from main builds between the releases may carry `media`, `identity`, `instance`, video `warmup`, `contributions`, or a root `m2ts`; none is hang-04, and a 0.22 reader ignores them. Upgrade those publishers.

## Decisions

Decided 2026-12-01 (maintainer, /quest-run); the [delta pass](/quest/m3/release/migrate-audit.md) records each.

- `Sync` losses in moq-mux, moq-hls (through moq-mux), and moq-json are accidental and restored by [#10183](https://github.com/moq-dev/moq/pull/10183). Their unwind-safety losses are documented, not restored.
- `container::Read` is marked `#[non_exhaustive]` before the cut; its note above says to match with a wildcard arm.
- The MSF catalog size limit is forward-ported by [#10101](https://github.com/moq-dev/moq/pull/10101).

## Notes for the cut

- [#9923](https://github.com/moq-dev/moq/pull/9923) and [#9924](https://github.com/moq-dev/moq/pull/9924) are merged on HEAD (86597301ed, 91599df5d7), though BRIEF.md lists them as open; this pass treats them as landed, so their Impact bullets apply except where a correction above supersedes them.
- The Disposition lists add a `Covered by its PR's Impact` line where the cut can take a PR's Impact text as is.
- moq-mux:
  - \#8395's Impact is truncated in `D-formats.json`; its PR body has the full moq-mux finish table (`Finished` types; `ts::programs`, `ts::passthrough`, `import::container` public).
  - \#8977's Impact asks the cut to rewrite the `media.*` notes; done in the join-interval correction.
  - \#8088's Impact asks the cut to change the #6250 entry to `with_cmaf`; done above. #6449's body flags the same entry's `"cmaf"` line.
  - \#8272's Impact asks the cut to say both `timeline` modules are gone; the join-interval correction covers release's.
  - moq-hls `Import` lost `Sync` from the same `Rendition` bound; [#10183](https://github.com/moq-dev/moq/pull/10183) restored it.
  - api-diff noise: `catalog::Stream` gaining `Send` (release bound `kio::MaybeSend` is `Send` on native), and `Binding` tuple to struct (private field).
  - "Catalog edits are fallible" and "Imports are typed" sit under the published `## 0.9 -> 0.10` and were left alone.
- hang and @moq/hang:
  - The cut reads Impact sections directly. Skip these hang and @moq/hang Impact bullets, which describe API no release had or was later reversed: #9807 and #9720 (`identity`/`instance`), #7489, #8960 (video `warmup`), #7943 (`contributions`), #8951 (hang `M2ts`), #8956 (`hang::health`, back as new API), #8088 (`Catalog.Audio.*`, `DEFAULT_MAX_BUFFER`), #9196 (`playhead`), #8984 (`wait`), #8298's hang line (`kio::clock::Wall::MOQ_EPOCH`, itself gone since #9770; see the corrected `sync` entry) and its `catalog::Range` rename (`ColorRange` is new API), and #9924's `health::Rendition::bitrate` and `@moq/hang` bullets (superseded above).
  - \#8920's Impact says the section helpers were already crate-private; they were public in 0.21 (`catalog::Section`, `deserialize_section`), hence the #6517 note.
  - The `## 0.20 -> 0.21` (rs) and `## 0.4 -> 0.5` (js) "timeline entry is archive" sections stay as history; the new `sync` entry supersedes them for 0.22.
- moq-json, @moq/json, and the retired packages:
  - moq-json 0.4 -> 0.5 needs no separate section: `git diff moq-json-v0.4.2 moq-json-v0.5.0` touches no public item; the major bump followed moq-flate 0.1 -> 0.2, the type `Error::Flate` carries, and that variant is gone now. If the cut wants the guide continuous, add `## 0.4 -> 0.5` with one line: "No source change: the bump follows moq-flate 0.2, whose `Error` `Error::Flate` carries."
  - `@moq/json`'s `## 0.3 -> 0.4` omits [#3718](https://github.com/moq-dev/moq/pull/3718) (`compression: boolean` became `"none" | "deflate"`) and [#3241](https://github.com/moq-dev/moq/pull/3241) (the `@zod/mini` peer). Both are moot for 0.22 (compression is gone, `@zod/mini` reversed by #7601), so the cut, which starts from 0.4.3, can leave that historical section as is.
  - [#7036](https://github.com/moq-dev/moq/pull/7036)'s Impact asks the cut to write `.wanted().is_some()` into moq-json's guide; [#9054](https://github.com/moq-dev/moq/pull/9054) made `wanted()` a `bool`, so use the correction above instead. Its `rs/moq-flate/MIGRATE.md` target no longer exists.
  - [#9550](https://github.com/moq-dev/moq/pull/9550)'s Impact lists moq-json among crates losing `abort_unwanted`; it was added by [#8906](https://github.com/moq-dev/moq/pull/8906) after 0.5.22, so moq-json's guide gets nothing from either.
  - The retired packages have no guide on `main`. Put their four notes in moq-net's and `@moq/net`'s 0.22 sections (the replacement API lives there), under a "Retired packages" heading beside `moq-pattern`/`@moq/pattern`, and point moq-json's and `@moq/json`'s compression entries at them.
  - `moq_json::bench::{diff, Diff}` exists behind the `bench` feature as test support; don't offer it as the replacement for the removed `moq_json::diff`.
- moq-msf / @moq/msf: release has a backport, [#9288](https://github.com/moq-dev/moq/pull/9288) (98aa7a5763), bounding MSF catalogs at 32 MiB serialized and resolved `initData`, that main never had: main instead shares resolved `initData` (`Arc<str>`, [#7949](https://github.com/moq-dev/moq/pull/7949)), so a catalog over 32 MiB that release refuses would parse on 0.22. Decided 2026-12-01: forward-port a catalog size limit before the cut, by [#10101](https://github.com/moq-dev/moq/pull/10101). moq-msf needs no note, since published 0.5.2 has the same limit. `@moq/msf` needs one, since published 0.3.1 has no byte limit: take it from [#10101](https://github.com/moq-dev/moq/pull/10101)'s Impact into the `js/msf` section, telling publishers to bring existing catalogs within 32 MiB before upgrading readers.
- moq-archive stays on the experimental 0.0.x line, so its section heading uses the next 0.0.x version, not 0.22.
- moq-loc and @moq/loc: retired by [#10683](https://github.com/moq-dev/moq/pull/10683); the cut writes their Missing notes into moq-mux's and `@moq/hang`'s guides, as their sections say.
