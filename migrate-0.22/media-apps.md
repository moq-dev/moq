# 0.22 migration ledger: native media and browser apps

## rs/moq-audio (moq-audio 0.1.24 -> 0.22.0)

### Corrections to `## Unreleased`

- "`Bus::channel` is `Bus::live`": drop. No release had `moq_audio::bus`: [#6797](https://github.com/moq-dev/moq/pull/6797) added it on `main` and [#8273](https://github.com/moq-dev/moq/pull/8273) renamed it before any publish. New API needs no migration note.
- "The bus routes sources into several mixes, advanced by a driver": drop, same reason (`Bus::read` never shipped; [#7726](https://github.com/moq-dev/moq/pull/7726) reshaped an unreleased API).
- "Playback fills a declared silence with comfort noise": [#8916](https://github.com/moq-dev/moq/pull/8916) renamed `Sink::end()` and `Sink::next()` to `silence()` and `resume()` before either shipped. Replace with:
  > ### Playback fills a declared silence with comfort noise
  >
  > `Sink::silence()` declares that the audio written so far is followed by a silence its publisher announced, such as a push-to-talk mute: once it has played, the sink plays comfort noise rather than running dry, and the `Observer` counts no gap. `Sink::resume()` starts the next utterance with the next write, one latency out, as a new sink's first write would. Call `silence()` at the decoder's `decode::Read::End` and `resume()` before the first frame after it. Existing callers need no change.
- "Playback follows a changing latency with received-audio stretch": `Input::LATENCY_MAX` is gone ([#8588](https://github.com/moq-dev/moq/pull/8588)). Replace with:
  > ### Playback follows a changing latency with received-audio stretch
  >
  > `Sink::set_latency(duration)?` updates the device callback's playout target without replacing the sink. The duration must be non-zero, fit the current ring (the target at the last device open or rebuild plus three seconds, less a 30 ms window), and stay within `moq_mux::container::DELAY_MAX`. Existing callers need no change: sinks stretch toward `Input::latency` by default. `buffered()` includes output staged by the stretcher, and the new `Sink::finish()` returns a `Drain` that plays it out. Missing input still plays silence; this adds no packet loss concealment.
- "Capture is one producer with independent consumers": [#8269](https://github.com/moq-dev/moq/pull/8269) removed `encode::Control` (its `start`, `stop`, and `replace` have no replacement), kept `encode::Publication`, made `publish_capture` return `(Publication, Driver)`, changed what `Capture::on_demand` does (since [#10687](https://github.com/moq-dev/moq/pull/10687) a capture encodes continuously unless `on_demand = true` defers encoding, keeping the microphone open), and made `Status::Failed` carry the error. `Bus::capture` is new API, not a migration step. Replace with (this also absorbs "Capture handles are `Control` and `Capture`"):
  > ### Capture is one producer with independent consumers
  >
  > Opening the device and publishing it are now separate. Open the device once with `capture::Producer::open(config).await?`, take a `capture::Consumer` per destination with `capture.consume()`, and drive `capture.run()` alongside the publish drivers. `encode::PublicationOptions` is `encode::Capture`: build it with `encode::Capture::new(consumer)` and set `encode` and `on_demand`. Its `capture: capture::Config` field is now the consumer, and its `clock` field is gone: samples are stamped on `catalog.clock()`.
  >
  > `encode::publish_capture(broadcast, catalog, capture)` is a plain fn returning `Result<(Publication, Driver), Error>`, replacing both the old `async` `publish_capture` and `Publication::new`:
  >
  > ```rust
  > let capture = moq_audio::capture::Producer::open(moq_audio::capture::Config::default()).await?;
  > let mut options = moq_audio::encode::Capture::new(capture.consume());
  > options.encode = encode_options;
  > let (publication, driver) = moq_audio::encode::publish_capture(broadcast, catalog, options)?;
  > tokio::try_join!(capture.run(), driver.run())?;
  > ```
  >
  > - `Publication::{start, stop, replace}` are gone. Drop the `Driver` to stop, which aborts the track with `Cancel`. To switch input, publish a new consumer as a new track; subscribers follow it through the catalog.
  > - `Driver<E>` has no type parameter.
  > - `Status::Stopped` is gone, `Status::Failed` is `Failed(Error)`, and `Status::Cancelled` is new (the `Driver` or its `run` future was dropped). `State::failure()` is gone and `State::status()` returns `&Status`; `Status` is no longer `Copy` or `Eq`, so compare with `matches!`.
  > - `encode::Level` is `moq_audio::Level`.
  > - `Capture::on_demand` (default `false`) encodes continuously. Set it `true` to keep the microphone open, retain raw audio up to the track's `max_age`, and encode the retained past only for each subscriber. No mode closes the device between subscribers any more.
  > - A capture failure is terminal: the driver sets `Status::Failed`, aborts the track at once (discarding retained audio), and returns the failure. There is no automatic reopen; open a new capture and publish again. Dropping the capture producer stops every consumer; dropping one consumer leaves the others running.
  > - Device channel counts above stereo are `Layout::Discrete`, since a microphone array declares no speaker positions. `publish_capture` refuses such a consumer under the default stereo config (and Opus in any config): request mono or stereo through `capture::Config::channels`, or set `encode.config.layout` to that same `Layout::Discrete` for a codec that carries it.
- "`decode::Options` takes a `Delay` and `estimate` ([#7311](https://github.com/moq-dev/moq/pull/7311), [#7597](https://github.com/moq-dev/moq/pull/7597))": 0.1.24 had `Options::max_age`, not `max_delay`, and no playout `delay` field; `Delay` is `moq_mux::container::Delay` since [#9316](https://github.com/moq-dev/moq/pull/9316), and its `max` is an `Option`. Replace with (this also absorbs "Decoder staleness is `max_delay`"):
  > ### `decode::Options::max_age` is `delay`, with `estimate` ([#4917](https://github.com/moq-dev/moq/pull/4917), [#7311](https://github.com/moq-dev/moq/pull/7311))
  >
  > `decode::Options::max_age: Duration` is `delay: decode::Delay` (`moq_mux::container::Delay`) plus `estimate: bool`. Set `delay.max = Some(max_age)`; `None` keeps groups as long as the publisher does. `delay.min` is the playout delay, where a cold join starts. `estimate` (default `true`) measures the playout delay from arrivals, never below `delay.min`; `false` holds exactly `delay.min`. `decode::Consumer::max_age()` is `max_delay()`, and `set_max_delay` moves it while reading.
- "Decoded reads carry gaps and encoder ends (#5687, #6475)": [#9797](https://github.com/moq-dev/moq/pull/9797) made `Read`, `Read::Gap`, and `Read::End` `#[non_exhaustive]`, and [#9923](https://github.com/moq-dev/moq/pull/9923) made `Gap::duration` a `std::time::Duration`. Replace with:
  > ### Decoded reads carry gaps and encoder ends ([#5687](https://github.com/moq-dev/moq/pull/5687), [#6475](https://github.com/moq-dev/moq/pull/6475))
  >
  > `decode::Consumer::read()` returns `decode::Read` events instead of bare frames: `Frame(frame)`, `Gap { timestamp, duration, .. }` for lost media (`duration` is a `std::time::Duration`), and `End { end, .. }` where the publisher stopped its encoder; `None` still means the track is finished. `Read` and both struct variants are `#[non_exhaustive]`: add `..` to the patterns and a wildcard arm.
  > Frames after an `End` that start before `end` are the stopped encoder's final PCM; the first at or past it comes from a fresh encoder.
  > Play `Read::Frame(frame)` as before, restart playback after a `Gap`, and expect the end of the current timeline at `End`.
- "Capture handles are `Control` and `Capture`": drop. [#8269](https://github.com/moq-dev/moq/pull/8269) removed `encode::Control` and kept `encode::Publication`; the `PublicationOptions` -> `Capture` rename is in the replacement "Capture is one producer with independent consumers".
- "Decoder staleness is `max_delay`": drop, folded into the replacement `decode::Options` entry (there is no `Options::max_delay` field).

### Missing notes

#### The `aac` and `aec` features are gone ([#8851](https://github.com/moq-dev/moq/pull/8851))

AAC decode and the echo canceller always compile. Delete `aac` from your `features` list (a `default-features = false` meant to drop it no longer trims anything). Replace `aec` with `capture` and `playback`, which `Engine::canceller` needs; the `aec` module itself is always available for caller-supplied PCM.

#### `encode::Settings` is `encode::Config`, and codec choice is `Backend` ([#6517](https://github.com/moq-dev/moq/pull/6517), [#9000](https://github.com/moq-dev/moq/pull/9000))

- `encode::Settings` is `encode::Config`: `Options::settings` is `Options::config`, `Encoder::new(&config)`, and `Encoder::settings()` is `config()`.
- `encode::Kind` is `encode::Backend` (`Auto`, `Software`) on `Config::backend`; `Kind::Named` is gone. `config.kind = Kind::Software` becomes `config.backend = Backend::Software`.
- `encode::Kind` is now the content hint `Voice` or `Music` on `Config::kind: Option<Kind>` (default `None`, the old tuning).
- `Config::dtx` is gone. Set `kind = Some(Kind::Voice)` for speech: that turns on DTX, and a `Producer` then publishes nothing while the talker is silent, declaring each pause as an end.
- `decode::Kind` is `decode::Backend`, `decode::Config::kind` is `backend`, and `Named` is gone.

#### Codecs return zero or more outputs ([#8270](https://github.com/moq-dev/moq/pull/8270))

`encode::Encoder::encode` and `decode::Decoder::decode` return `Result<(), Error>`. Pull the outputs with `receive`, and call `flush` after the last input:

```rust
encoder.encode(&pcm)?;
while let Some(packet) = encoder.receive()? {
    // publish packet
}

decoder.decode(&packet)?;
while let Some(decoded) = decoder.receive()? {
    // play decoded
}
```

#### `encode::Producer` has no type parameter, and `finish` returns `Finished` ([#6398](https://github.com/moq-dev/moq/pull/6398), [#8395](https://github.com/moq-dev/moq/pull/8395))

`encode::Producer<E>` is `encode::Producer`; `Producer::new` stays generic over the catalog it takes, so only named types change. `Producer::finish(&mut self)` is `finish(self) -> Result<encode::Finished, Error>`. Hold the `Finished` (it keeps `track_name`, `demand`, and `abort`) as long as you held the producer; a producer kept in a field moves out with `Option::take`.

#### Volume and peak are on the sink's `Control` ([#8269](https://github.com/moq-dev/moq/pull/8269))

`playback::Sink::{set_volume, volume, peak}` are gone. Call them on `sink.control()`, which already had them.

#### `Input::LATENCY_MAX` is `moq_mux::container::DELAY_MAX` ([#8588](https://github.com/moq-dev/moq/pull/8588))

`playback::Input::LATENCY_MAX` is gone. Use `moq_mux::container::DELAY_MAX`, the same 10 s ceiling.

#### `Format::is_planar` and `Format::is_float` are gone ([#8461](https://github.com/moq-dev/moq/pull/8461))

Match the variants instead: `U8Planar | S16Planar | S32Planar | F32Planar` for planar, `F32 | F32Planar` for float.

#### Devices are `#[non_exhaustive]` ([#9797](https://github.com/moq-dev/moq/pull/9797))

`playback::Device` and `capture::Device` cannot be built with a struct literal; only `playback::devices()` and `capture::devices()` return them. Add `..` when destructuring one.

#### `Layout::Discrete` holds a `NonZeroU32`, and `Frame::new` takes the timestamp first ([#9923](https://github.com/moq-dev/moq/pull/9923))

`Layout::Discrete(n)` is `Layout::Discrete(NonZeroU32::new(n).ok_or(..)?)`, or use `Layout::from_channels(n)?`. `Frame::new(data, timestamp)` is `Frame::new(timestamp, data)`.

### Auto-trait changes

- `playback::Sink` lost `UnwindSafe` and `RefUnwindSafe`: it now holds a `tokio::sync::oneshot::Receiver` for its drain ([#4624](https://github.com/moq-dev/moq/pull/4624), which added `Sink::finish`). A byproduct of a real feature, harmless in practice; no restore. Note:
  > `playback::Sink` is no longer `UnwindSafe` or `RefUnwindSafe`. Wrap a closure that captures one in `std::panic::AssertUnwindSafe` before `catch_unwind`.
- `encode::Status` lost `UnwindSafe` and `RefUnwindSafe` (and `Copy`, `PartialEq`, `Eq`): `Status::Failed(Error)` now carries `moq_audio::Error`, which was already neither in 0.1.24 ([#8269](https://github.com/moq-dev/moq/pull/8269)). Intended. Covered by the replacement "Capture is one producer" entry (`matches!`), plus:
  > `encode::Status` is no longer `UnwindSafe` or `RefUnwindSafe`, since it carries the failure; wrap it in `std::panic::AssertUnwindSafe` if you need to.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #4917, #5146, #5687, #6475, #6797 (`Level` at the crate root; its bus never shipped), #7311, #7597, #7706, #7856, #8916, #4184 and `8e7e612d3e` (capture handles), #7238 (`on_demand` default, in the capture entry), #9316 (`Delay` type, in the `decode::Options` entry).
- Covered by the Missing notes above: #6398, #6517, #8269 (also the capture replacement entry), #8270, #8395, #8461, #8588, #8851, #9000, #9797, #9923.
- No note needed:
  - Unreleased API only (no release had it): #7726 and #8273 (bus), #8274 (mix-minus), #7725 (retained audio across a stop), #7942 (a test-trace field; the declared-silence behavior is in the comfort-noise entry), #8722 (`Sink::due`, observer fields), #8906 and #9550 (`abort_unwanted` added then removed; `Producer::requested` is additive; a refused rendition now aborts with `NotFound`, a minor behavior change), #8121 (`Options::join` is a new field), #7607 (bus mix reader), `8c62e88b27` (`is_used` never on audio's producer).
  - Updated callers of another crate's change, no moq-audio surface change: #9967, #9930, #9848, #9875, #9719, #9794, #9714, #9490, #9467, #9409, #9359, #9265, #9196, #9150, #9054, #8984, #8977, #8961, #8638, #8220, #8298, #8247, #8007, #7806, #7678, #7864, #7729, #7652, #7218, #7027, #7172, #7110, #6937, #6783, #6750, #6171, #6138, #6298, #6595, #6176, #5924, #5930, #5725, #5732, #5681, #5715, #5311, #5429, #5288, #5083, #4826, #4973, #4034, #4032, #4242.
  - Internal: #6421 (codec resource release), #9996 (moq-opus dependency renamed kopus; no moq-audio API).

## rs/kopus (kopus unpublished; moved to moq-dev/kodecs as kodecs-opus 0.1.0)

### Corrections to `## Unreleased`

None.

### Missing notes

None.

### Auto-trait changes

None.

### Disposition

- No note needed: #9996 (`moq-opus` was never published, so there is no predecessor to migrate from), and [#10050](https://github.com/moq-dev/moq/pull/10050) moved the crate to moq-dev/kodecs, which first-published it as `kodecs-opus` 0.1.0; this cut publishes neither `kopus` nor `kodecs-opus`, and `moq-audio`'s use of it is internal.

## rs/moq-opus (moq-opus, never published; now kopus)

### Corrections to `## Unreleased`

None.

### Missing notes

None.

### Auto-trait changes

None.

### Disposition

- No note needed: #9797 (raw C API made private before any publish; `moq-opus` never shipped and is now `kopus`).

## rs/moq-video (moq-video 0.1.24 -> 0.22.0)

### Corrections to `## Unreleased`

- "`decode::Options::max_delay` is `delay` ([#7311](https://github.com/moq-dev/moq/pull/7311), [#7597](https://github.com/moq-dev/moq/pull/7597))": 0.1.24's field is `max_age`, not `max_delay`, and `Delay` is `moq_mux::container::Delay` since [#9316](https://github.com/moq-dev/moq/pull/9316). Replace with (this also absorbs "Decoder staleness is `max_delay`"):
  > ### `decode::Options::max_age` is `delay` ([#4917](https://github.com/moq-dev/moq/pull/4917), [#7311](https://github.com/moq-dev/moq/pull/7311))
  >
  > `decode::Options::max_age: Duration` is `delay: decode::Delay` (`moq_mux::container::Delay`). Replace `max_age: d` with `delay: Delay { min: Some(playout), max: Some(d) }`: `min` is your playout delay, where a cold join starts, and `max` (`None` for no limit) is the old max age. `decode::Consumer::max_delay()` and `set_max_delay()` read and move it while reading.
- "A capture reopened onto a new identity publishes a new track ([#7110](https://github.com/moq-dev/moq/pull/7110))": since [#8964](https://github.com/moq-dev/moq/pull/8964) this is the raw-frame `encode::Producer` and its `write`, not `publish`. Replace with:
  > ### A capture reopened onto a new identity publishes a new track ([#7110](https://github.com/moq-dev/moq/pull/7110))
  >
  > When a reopened camera or encoder emits a different codec string than the probed rendition, such as a higher level for a larger mode, `encode::Producer` publishes under the next free `<name>/<n>` and finishes the old track.
  > `Producer::demand` follows the current track, so read it again after `write` rather than holding the first one.
- "Decoded reads carry gaps and encoder ends (#6475)": [#9923](https://github.com/moq-dev/moq/pull/9923) made `Read`, `Gap`, and `End` `#[non_exhaustive]` and `Gap::duration` a `std::time::Duration`. Replace with:
  > ### Decoded reads carry gaps and encoder ends ([#6475](https://github.com/moq-dev/moq/pull/6475))
  >
  > `decode::Consumer::read()` returns `decode::Read` events instead of bare frames, the same shape as `moq_audio::decode::Read`: `Frame(frame)`, `Gap { timestamp, duration, .. }` for lost media (`duration` is a `std::time::Duration`), and `End { end, .. }` where the publisher stopped its encoder; `None` still means the track is finished. `Read` and both struct variants are `#[non_exhaustive]`.
  > Match `decode::Read::Frame(frame)` where you took the frame before, and add a `_ => {}` arm to keep the old behavior.
  > An `End` now drains the decoder, so the last picture before a pause arrives without waiting for the next one.
- "`encode::Producer` takes a catalog reservation (#5715)": overturned. [#8269](https://github.com/moq-dev/moq/pull/8269) made `new` take the track and removed `with_track`, [#8372](https://github.com/moq-dev/moq/pull/8372) made `publish` take one `&Encoded`, [#8964](https://github.com/moq-dev/moq/pull/8964) renamed the type `encode::Publisher` (`encode::Producer` now encodes raw frames), and [#8946](https://github.com/moq-dev/moq/pull/8946) made `finish` return `Finished`. Replace with (this also absorbs "Producers drop `tick`, `idle`, and `observe_lag` (#4915)"):
  > ### `encode::Producer` is `encode::Publisher`, and `encode::Producer` encodes raw frames ([#5715](https://github.com/moq-dev/moq/pull/5715), [#8964](https://github.com/moq-dev/moq/pull/8964))
  >
  > The 0.1 `encode::Producer`, which published encoded access units, is `encode::Publisher`:
  >
  > - `Publisher::new(track, reserved, rendition)` takes the track and a `moq_mux::catalog::Reserved` instead of the broadcast and the catalog, so the caller declares the encoder's join interval. `with_track` is gone. Create the track yourself: `let reserved = catalog.reserve().with_interval(join); let track = broadcast.unique_track(".avc3", reserved.track_info(hang::catalog::PRIORITY.video)); let publisher = encode::Publisher::new(track, reserved, rendition)?;`.
  > - `Publisher` has no catalog type parameter (`Producer<E>` was generic); only named types change.
  > - `publish` takes one `&Encoded`; call it once per access unit.
  > - `tick`, `idle`, and `observe_lag` are gone: delete the calls, and disable a rendition with `Publisher::set_enabled(false)`.
  > - `finish(&mut self)` is `finish(self) -> Result<encode::Finished, Error>`; hold the `Finished` while the track should stay published, and call `abort` on it.
  >
  > If you ran an `Encoder` or `Sink` by hand and fed its output to the old producer, replace the loop with the new raw-frame producer: `let mut producer = encode::Producer::new(&broadcast, catalog, encode::Options::new(config)).await?;`, then `producer.write(frame).await?` per frame and `producer.finish().await?`. It follows the bandwidth grant, opens its own encoder, and its `cut`, `set_bitrate`, and `discontinuity` are `async`.
- "Capture takes one `encode::Capture`": [#6517](https://github.com/moq-dev/moq/pull/6517) folded `encode::Options` into `Capture` (there is no `encode` field), [#8269](https://github.com/moq-dev/moq/pull/8269) made `publish_capture` a plain fn returning `(Publication, Driver)`, [#7164](https://github.com/moq-dev/moq/pull/7164) changed the default to encode while unwatched, and [#9923](https://github.com/moq-dev/moq/pull/9923) renamed `kind` to `backend`. Replace with:
  > ### Capture takes one `encode::Capture`, and returns a `Publication` and a `Driver`
  >
  > `publish_capture(broadcast, catalog, capture, encode, clock).await` is `publish_capture(broadcast, catalog, encode::Capture)`, a plain fn returning `Result<(Publication, Driver<E>), Error>`. Run the driver: `let (publication, driver) = publish_capture(..)?; driver.run().await?`. `Publication::state()` and `changed()` report its `Status` (`Waiting`, `Starting`, `Live`, `Failed(Error)`, `Ended`, `Cancelled`); drop the `Driver` to stop.
  >
  > Build `encode::Capture::default()` and set `capture` (the `capture::Config`), plus `bitrate`, `codec`, `backend`, and `bandwidth`, which were `encode::Options`'s fields (`Options::kind` is `Capture::backend`). There is no `clock`: the driver stamps on `catalog.clock()`.
  >
  > The capture now encodes while no one watches, keeping the camera open. Set `on_demand = true` for 0.1's behavior of capturing only while subscribed.
- "`Encoded` marks keyframes (#4295)": [#9923](https://github.com/moq-dev/moq/pull/9923) reordered the arguments. Replace with:
  > ### `Encoded` marks keyframes ([#4295](https://github.com/moq-dev/moq/pull/4295), [#9923](https://github.com/moq-dev/moq/pull/9923))
  >
  > `encode::Encoded::new(payload, timestamp)` is `Encoded::new(timestamp, payload, keyframe)`, and `Encoded::keyframe` reads it.
- "Producers drop `tick`, `idle`, and `observe_lag` (#4915)": drop, folded into the replacement `encode::Publisher` entry.
- "External Vulkan and DMA-BUF inputs (#4975)": [#6517](https://github.com/moq-dev/moq/pull/6517) made `DmaBuf::new` and `DmaBufLayout` private, so the `DmaBuf::new` sentence describes no public API; [#4136](https://github.com/moq-dev/moq/pull/4136) also made `frame::cuda::Frame::resize` private. Replace with:
  > ### External Vulkan inputs ([#4975](https://github.com/moq-dev/moq/pull/4975))
  >
  > On Linux, `Surface::Vulkan` no longer requires the `nvidia` feature.
  > `frame::vulkan::Importer`, `ImportError`, and `frame::cuda::Converter` are gone; `Surface::Cuda` stays for NVDEC output, and `frame::cuda::Frame::resize` is private (resize through `Frame::resize`).
  > Replace `Importer::new` and `import` with `frame::vulkan::Slot::new(frame::vulkan::Handles { memory, timeline }, image, owner)`, which takes exported handles, an `Image`, and a producer guard.
  > Bind eager open to an external device with `encode::Config::input`; an unsupported device is refused instead of falling back to software.
- "Decoder staleness is `max_delay`": drop, folded into the replacement `decode::Options` entry.

### Missing notes

#### Cargo features ([#8851](https://github.com/moq-dev/moq/pull/8851), [#8891](https://github.com/moq-dev/moq/pull/8891))

- `dmabuf` is gone: delete it. The DMA-BUF types are always available on Linux.
- `v4l2` and `vaapi` are default features. A `default-features = false` build names them as before.
- `pipewire` drives the portal through ashpd's `async-io` backend. A crate that enables `moq-video/pipewire` and depends on `ashpd` directly must set `ashpd = { version = "0.13", default-features = false, features = ["async-io"] }`, since ashpd's `tokio` and `async-io` backends refuse to build together.

#### Crate re-exports are gone ([#8247](https://github.com/moq-dev/moq/pull/8247))

`moq_video::{ndk, objc2_core_foundation, objc2_core_video, windows}` and `moq_video::render::wgpu` are removed. Depend on the crate directly at the version moq's `Cargo.lock` uses (`ndk` 0.9, `objc2-core-foundation`/`objc2-core-video` 0.3, `windows` 0.62, `wgpu` 30).

#### `Kind` is `Backend`, and errors hold a `String` ([#9923](https://github.com/moq-dev/moq/pull/9923))

- `encode::Kind` and `decode::Kind` are `encode::Backend` and `decode::Backend`; `encode::Config::kind` and `decode::Config::kind` are `backend`.
- `Error::Render` and `Error::Codec` hold a `String`, and `From<anyhow::Error>` is gone: replace `?` on an `anyhow::Error` with `.map_err(|err| Error::Codec(format!("{err:#}")))?`. `Error` is `Clone`.

#### The GOP is a join duration ([#8121](https://github.com/moq-dev/moq/pull/8121))

`encode::Gop` and `encode::Config::gop` are gone. `config.gop = Gop::keyframe_every(d, fps)` is `config.join = d`, and `Gop::Keyframe { interval: n }` is `config.join` set to `n` frames as a `Duration`. A zero `join` is refused with `Error::ZeroJoin`, which replaces `Error::InvalidGop`. `config.effective_join()` reads the interval the encoder uses.

#### Codecs split submission from receive ([#8372](https://github.com/moq-dev/moq/pull/8372))

`encode::Encoder::encode`, `decode::Decoder::decode`, and their async `Sink`s' `encode`/`decode` return `Result<(), Error>`; pull outputs with the new `receive` (synchronous on the `Sink`s). `flush` returns `Result<(), Error>`, and `Encoder::finish` and `encode::Sink::finish` are gone:

```rust
encoder.encode(&frame)?;
while let Some(encoded) = encoder.receive()? {
    // publish encoded
}
// At end of stream:
encoder.flush()?;
while let Some(encoded) = encoder.receive()? { /* .. */ }
```

#### `Frame::new` takes the timestamp first ([#9923](https://github.com/moq-dev/moq/pull/9923))

`Frame::new(surface, timestamp)` is `Frame::new(timestamp, surface)`.

#### Devices are config fields, not environment variables ([#8305](https://github.com/moq-dev/moq/pull/8305), [#8940](https://github.com/moq-dev/moq/pull/8940))

moq-video no longer reads `MOQ_VAAPI_DEVICE`, `MOQ_V4L2_ENCODER`, or `MOQ_V4L2_DECODER`. Set `device: moq_video::Device` on `encode::Config`, `decode::Config`, `resize::Config`, or `encode::Capture`: `Device::Render(path)` for a VA-API render node and `Device::Video(path)` for a V4L2 node. A named node is used even when it fails to open. `resize::Config` is no longer `Copy`. `moq` CLI users are unaffected: its flags still read those variables.

#### Capture selections and listings can grow ([#8742](https://github.com/moq-dev/moq/pull/8742), [#8940](https://github.com/moq-dev/moq/pull/8940))

- `capture::Source::Display(None)` is `Source::Display(DisplaySelection::default())`, and `Source::Display(Some(id))` is `Source::Display(DisplaySelection::new(id))`; read the id as `selection.id`.
- `capture::{Camera, Mode, Display, Window, App}` are `#[non_exhaustive]`: build none with a struct literal, and destructure with `..`.
- `capture::Config::cursor: bool` is `capture::Cursor`: `true` is `Cursor::Drawn`, `false` is `Cursor::Hidden`.

#### `Surface::to_bgra` is gone ([#8461](https://github.com/moq-dev/moq/pull/8461))

`Surface::to_bgra` and `convert::Bgra` are removed. Use `to_rgba` and swap the red and blue bytes.

### Auto-trait changes

- `decode::Consumer` lost `Sync`: since [#8857](https://github.com/moq-dev/moq/pull/8857) it keeps an in-flight read as a `Pin<Box<dyn Future + Send>>` so a cancelled `read()` resumes. Accidental: nothing needs `&Consumer` shared across threads to be unsound, and 0.1.24 was `Sync`. [#10183](https://github.com/moq-dev/moq/pull/10183) restored it by holding the reader slot in a `SyncWrapper`, reached only through `&mut self`; no note ships.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #4295, #4915, #4917, #4975, #5715, #5771, #5808, #6398, #6475, #6653, #6806, #7110, #7311, #7597, #9316, #4136 (`cuda::Frame::resize`), #4184, `fd114eb41f`, and `8e7e612d3e` (capture handles, net in the `encode::Capture` entry), #6517 (`Options` folded into `Capture`; `DmaBuf::new` private), #7164 (`on_demand`), #8269 (`publish_capture` and `Publisher::new`), #8946, #8964.
- Covered by the Missing notes above: #8121, #8247, #8305, #8372, #8461, #8742, #8851, #8891, #8940, #9923.
- No note needed:
  - Additive, or unreleased API only: #7376 (two-decoder refresh), #8906 and #9550 (`abort_unwanted` added then removed; `requested` is additive), #9920 (`abort_handle` added), #6781 (`set_enabled` added), #6633 (`moq_video::ENV` added, then removed with the device config fields), #9359 (`Codec::as_str` added), #8298 (`color::Range` is now hang's `ColorRange`, same type path `moq_video::color::Range`, and `color` was private in 0.1.24).
  - Behavior only, no API change: #9908 (Android `Auto` uses MediaCodec), #8693 (NVENC resizes on the GPU), #9367, #9366, #9363 (moq-vaapi, moq-v4l, moq-nvenc soundness; no moq-video surface change).
  - Updated callers of another crate's change: #9967, #9931, #9848, #9875, #9719, #9794, #9770, #9529, #9490, #9409, #9281, #9265, #9150, #9054, #8941, #8977, #8961, #8960, #8638, #8588, #8395, #8220, #8276, #8235, #8088, #8140, #7806, #7607, #7864, #7652, #7218, #7027, #7172, #6937, #6783, #6751, #6464, #6669, #6171, #6138, #6453, #6624, #6298, #6595, #6440, #6168, #6249, #5924, #5930, #5725, #5732, #5681, #5311, #5429, #5288, #5252, #4034, #4288, #4032.

## rs/moq-transcode (moq-transcode 0.1.24 -> 0.22.0)

### Corrections to `## Unreleased`

- "Ladder resolution names its short side": [#9923](https://github.com/moq-dev/moq/pull/9923) also made `ladder::Error`'s bitrates a `moq_net::bandwidth::Rate`. Replace with:
  > ### Ladder resolution names its short side
  >
  > `Rung::height` is `short_side`, and `Rung::new` takes the shorter coded dimension, not always the height.
  > The scalar fields in `ladder::Error::Empty` and `Unordered` are `short_side` and `below_short_side`.
  > For landscape output the value is unchanged; for portrait output it is the width, and the other dimension follows the source aspect ratio.
  > `ladder::Error`'s `bitrate` and `below_bitrate` fields are `moq_net::bandwidth::Rate` instead of `u64`; read `.as_bps()`.
- "OpenH264 is opt-in (#5771)": the default features are now `nvidia`, `v4l2`, and `vaapi` ([#8851](https://github.com/moq-dev/moq/pull/8851) made moq-video's `v4l2` and `vaapi` default). Replace with:
  > ### OpenH264 is opt-in ([#5771](https://github.com/moq-dev/moq/pull/5771))
  >
  > The default features are `nvidia`, `v4l2`, and `vaapi`, without `openh264`, so a GPU-less host has no H.264 encoder or decoder.
  > Add `features = ["openh264"]` to keep the software fallback.

### Missing notes

#### `Config` nests codec settings by role ([#8305](https://github.com/moq-dev/moq/pull/8305), [#8940](https://github.com/moq-dev/moq/pull/8940), [#9923](https://github.com/moq-dev/moq/pull/9923))

`Config::decoder` and `Config::encoder` are role structs, `moq_transcode::Decoder` and `moq_transcode::Encoder` (both `#[non_exhaustive]`, built from `Default`), instead of a `moq_video` `Kind`:

- `config.decoder = kind` is `config.decoder.backend = moq_video::decode::Backend::..`, and `config.encoder = kind` is `config.encoder.backend = moq_video::encode::Backend::..`.
- The VA-API render node and V4L2 nodes, which moq-video read from `MOQ_VAAPI_DEVICE`, `MOQ_V4L2_DECODER`, and `MOQ_V4L2_ENCODER`, are `config.decoder.device` and `config.encoder.device` (`moq_video::Device::Render(path)` or `Device::Video(path)`). moq-video no longer reads the environment.

#### Rendition updates and framerates ([#6653](https://github.com/moq-dev/moq/pull/6653), [#9923](https://github.com/moq-dev/moq/pull/9923))

`active::Update` is `#[non_exhaustive]`: destructure it with `..`. `active::Rendition::framerate()` returns `Option<moq_video::FrameRate>` (was `moq_video::Rate`).

### Auto-trait changes

- `Transcoder` and `Config` lost `UnwindSafe` and `RefUnwindSafe`: `Config::sessions` (`Sessions`, a shared encoder-session budget) holds an `Arc` of a semaphore ([#8725](https://github.com/moq-dev/moq/pull/8725)), and `Transcoder` holds the `Config`. A byproduct of an intended shared budget; harmless, no restore. Note:
  > `Config` and `Transcoder` are no longer `UnwindSafe` or `RefUnwindSafe`, since `Config::sessions` is shared between clones. Wrap a closure that captures one in `std::panic::AssertUnwindSafe` before `catch_unwind`.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #5771, #6843, #6624 (ladder short side).
- Covered by the Missing notes above: #6653, #8305, #8940, #9923.
- No note needed:
  - Behavior only: #9714 (a clockless source catalog is mirrored on the source timeline), #7164 (capture default, not transcode surface).
  - Updated callers of another crate's change, no moq-transcode surface change: #9967, #9979, #9924, #9848, #9719, #9686, #9490, #9409, #9316, #9281, #9223, #9265, #9228, #9130, #9150, #9054, #8910, #8977, #8961, #8852, #8851, #8638, #8220, #8372, #8276, #8121, #8017, #7806, #7607, #7678, #7736, #7873, #7729, #7652, #7691, #7597, #7218, #7027, #7036, #7172, #6783, #6752, #6751, #6750, #6744, #6760, #6464, #6428, #6465, #6171, #6298, #6526, #6249, #6060, #5930, #5725, #5808, #5681, #5715, #5664, #5560, #4904, #4915, #4034, #4295, #4152, #4032.

## rs/moq-nvenc (moq-nvenc 0.1.2: retired; now kodecs-nvenc 0.1.0)

`rs/moq-nvenc` and its `MIGRATE.md` moved to moq-dev/kodecs as `kodecs-nvenc`
([#10055](https://github.com/moq-dev/moq/pull/10055)), so this crate gets no
0.22 release; its final patch only points at `kodecs-nvenc`. `kodecs-nvenc`'s
`MIGRATE.md` covers #9363 and #8693 but not #8461. The note below has no guide
in this repository to live in: put it in the cut's top-level release notes,
where `doc/setup/upgrade.md` links `kodecs-nvenc`'s guide.

### Missing notes

#### moq-nvenc is now kodecs-nvenc ([#10055](https://github.com/moq-dev/moq/pull/10055), [#9363](https://github.com/moq-dev/moq/pull/9363), [#8693](https://github.com/moq-dev/moq/pull/8693), [#8461](https://github.com/moq-dev/moq/pull/8461))

Replace `moq-nvenc = "0.1"` with `kodecs-nvenc = "0.1"` and `moq_nvenc::` with `kodecs_nvenc::`. Against `moq-nvenc` 0.1.2, `kodecs-nvenc` 0.1.0 also:

- Binds sessions and their buffers to one thread: `Buffer`, `Bitstream`, `RegisteredResource`, and `Submission` are no longer `Send`. Create the `Session` and its buffers on the thread that encodes with them.
- Makes `Session::register_cuda_resource` `unsafe` (the caller vouches that `pitch` is the row stride in bytes and that the allocation covers every plane of the session's format at that stride, e.g. 1.5 × `pitch` × height for NV12), and has `Session::encode_picture` and `end_of_stream` take `&mut self`; `encode_picture`'s error is `Rejected<I>`, which hands back `.input` and `.output` to retry after `EncoderBusy`. Encoding after `end_of_stream` fails with `ErrorKind::InvalidCall`.
- No longer maps a resource when registering it: call `RegisteredResource::map()` before each `encode_picture` and pass the returned `MappedResource`; it unmaps when `Submission::finish` hands it back and it drops. Write the allocation only while it is unmapped.
- Drops Windows: it no longer loads `nvEncodeAPI64.dll` or `nvcuvid.dll`, and loading fails there with `LoadError`, as on macOS.

### Auto-trait changes

- `RegisteredResource`, `Buffer`, `Submission`, and `Bitstream` lost `Send` ([#9363](https://github.com/moq-dev/moq/pull/9363)): intended soundness fix (the old `unsafe impl Send` let CUDA-context-bound handles cross threads). Covered by the Missing note above.

### Disposition

- Covered by the Missing note above: #10055, #9363, #8693, #8461.
- No note needed: #4032 (updated callers only).

## rs/moq-v4l (moq-v4l 0.1.0: retired; now kodecs-v4l 0.1.0)

`rs/moq-v4l` and its `MIGRATE.md` moved to moq-dev/kodecs as `kodecs-v4l`
([#10052](https://github.com/moq-dev/moq/pull/10052)), so this crate gets no
0.22 release; its final patch only points at `kodecs-v4l`. The note below has
no guide in this repository to live in: put it in the cut's top-level release
notes, where `doc/setup/upgrade.md` links `kodecs-v4l`'s guide.

### Missing notes

#### moq-v4l is now kodecs-v4l ([#10052](https://github.com/moq-dev/moq/pull/10052), [#7459](https://github.com/moq-dev/moq/pull/7459), [#9366](https://github.com/moq-dev/moq/pull/9366))

Replace `moq-v4l = "0.1"` with `kodecs-v4l = "0.1"` and `moq_v4l::` with `kodecs_v4l::`. Against `moq-v4l` 0.1.0, `kodecs-v4l` 0.1.0 also:

- Removes `control`, `Control`, `Device::{query_controls, control, set_control, set_controls}`, and the empty `v4l2::videodev` module. Use the raw `v4l2` ioctl layer for controls.
- Spells `buffer::Type::VbiCaputre` as `VbiCapture` (still value 4).
- Returns `io::Result<OwnedFd>` from `v4l2::open` and removes `v4l2::close`: keep the `OwnedFd`, drop it to close, and pass `fd.as_raw_fd()` to `ioctl` and `mmap`.
- Drops `io::mmap::Stream`'s lifetime parameter: write `Stream` for `Stream<'_>` or `Stream<'static>`. Output mmap streams now stream, and `with_buffers` fails on zero buffers.

### Auto-trait changes

None.

### Disposition

- Covered by the Missing note above: #10052, #7459, #9366.

## rs/moq-vaapi (moq-vaapi 0.2.1: retired; now kodecs-vaapi 0.1.0)

`rs/moq-vaapi` moved to moq-dev/kodecs as `kodecs-vaapi`
([#10406](https://github.com/moq-dev/moq/pull/10406)), so this crate gets no
0.22 release; its final patch (0.2.2, pending) only points at `kodecs-vaapi`. `kodecs-vaapi`'s
`MIGRATE.md` covers only the rename and the encoder `Config` literal, not the
breaks from #8235, #8921, or #9367. The note below has no guide in this
repository to live in: put it in the cut's top-level release notes, where `doc/setup/upgrade.md`
links `kodecs-vaapi`'s guide.

### Missing notes

#### moq-vaapi is now kodecs-vaapi ([#10406](https://github.com/moq-dev/moq/pull/10406), [#8235](https://github.com/moq-dev/moq/pull/8235), [#8921](https://github.com/moq-dev/moq/pull/8921), [#9367](https://github.com/moq-dev/moq/pull/9367))

Replace `moq-vaapi = "0.2"` with `kodecs-vaapi = "0.1"` and `moq_vaapi::` with `kodecs_vaapi::`. Against `moq-vaapi` 0.2.1, `kodecs-vaapi` 0.1.0 also:

- Exports only the H.264 and H.265 `encode`, `decode`, `vpp`, and `dmabuf` drivers and the types they take. Everything else leaves the public API; there is no replacement in this crate, so depend on a libva bindings crate directly for raw access:
  - `color::{Color, Matrix}` is `kodecs_vaapi::{Color, Matrix}`, and `codec::Codec` is `kodecs_vaapi::Codec`.
  - The raw libva bindings (`VA*`, `_VA*`, and `VA_*` constants) are gone, except `VAEntrypoint`, `VAImage`, `VAImageFormat`, `VAProfile`, and the `VA_FOURCC_*`/`VA_RT_FORMAT_*` constants moq-video uses. Name `VAImage` and `VAImageFormat`, not `_VAImage` and `_VAImageFormat`.
  - `buffer`, `bitstream_utils`, `codec::{h264, h265}`, `Context`, `Config`, `Picture`, `GenericValue`, `MemoryType`, `SurfaceMemoryDescriptor`, `Resolution`, and the `dmabuf::drm` fourccs are gone, as are the AV1, VP8, VP9, MPEG-2, and JPEG buffer types.
  - `Display::{handle, get_config_attributes, create_context, create_config}` and `Surface::{id, as_id_vec, query_status, query_error}` are private.
- Logs through `tracing` instead of `log`.
- Takes `&mut Surface` in `Image::derive_from`, and drops `Picture::derive_image`: pass `&mut surface`, or use `Image::create_from` from a shared borrow.
- No longer implements `AsMut<[u8]>` for `Image`. To upload, write through `ImageMut`: `let mut image = ImageMut::create_uninitialized(&mut surface, format)?;`, write `image.as_mut()`, then `image.put()?`. Dropping it without `put` discards the writes, and its bytes start unspecified.
- Drops `encode::Config::new`: build `encode::Config` with named fields, setting `codec: Codec::H264`, `device: None`, and `color: Color::infer(height)` for the old constructor's defaults. `gop` is a `NonZeroU32`.
- Fails `Encoder::new` for an odd or zero width or height.

### Auto-trait changes

- `_VAImage` and `_VAImageFormat` "lost `Send`" (and `Sync`, `Unpin`, `Copy`, `Debug`, ...) only in the report: [#8921](https://github.com/moq-dev/moq/pull/8921) made the underscore structs unnameable, leaving them reachable only through the `VAImage` and `VAImageFormat` aliases, which cargo-semver-checks does not follow. Both are plain `#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]` structs of integers, so they are `Send` and `Sync`. Not a #9367 soundness change, as BREAKING.md section 3.10 says; no note beyond naming the aliases (in the Missing note above).

### Disposition

- Covered by the Missing note above: #10406, #8235, #8921, #9367.

## js/signals (@moq/signals 0.2.6 -> 0.22.0)

### Corrections to `## Unreleased`

- "Timers take a `Nano` (#5706)": [#8295](https://github.com/moq-dev/moq/pull/8295) replaced `Nano`/`Milli` with `@moq/clock`'s `Duration`, and [#8942](https://github.com/moq-dev/moq/pull/8942) removed `effect.timeout`. Replace with:
  > ### Timers take a `Duration` ([#5706](https://github.com/moq-dev/moq/pull/5706), [#8295](https://github.com/moq-dev/moq/pull/8295))
  >
  > `effect.timer` and `effect.interval` take a `Duration` from `@moq/clock` instead of milliseconds, and run on the installed clock. Convert with `Duration.millis(250)`.

### Missing notes

#### `@moq/signals/dom`, `@moq/signals/react`, and `@moq/signals/solid` are gone ([#8446](https://github.com/moq-dev/moq/pull/8446), [#9921](https://github.com/moq-dev/moq/pull/9921), [#9956](https://github.com/moq-dev/moq/pull/9956))

`@moq/signals` is framework-free: it has no subpath entrypoints and no React or Solid peer dependency. Copy the adapter you used into your app (each is 20 to 50 lines built on `subscribe`/`watch` and `peek`), or use any DOM or framework library. The `@moq/boy` demo keeps a private Solid copy in `demo/boy/src/ui/solid.ts`.

#### A signal notifies on a change, however it was written ([#8942](https://github.com/moq-dev/moq/pull/8942))

- `Signal.update(fn)` no longer notifies when `fn` returns a value equal to the current one. A callback that changes the value in place and returns it becomes `mutate`: `s.update((list) => { list.push(x); return list; })` is `s.mutate((list) => list.push(x))`. To notify for an equal value on purpose, write `s.set(s.peek(), true)`.
- `update` and `mutate` lose their second (`notify`) parameter: drop the argument.
- `set(value, false)` is gone: the second parameter of `set` is now `force?: true`, and a silent write has no replacement. A subclass that overrides `set(value, notify?: boolean)` changes the parameter to `force?: true`.
- `Effect.timeout(fn, duration)` is gone. Create the child yourself: `const child = new Effect(fn); effect.timer(() => child.close(), duration); effect.cleanup(() => child.close());`.

#### `Getter` requires `watch` ([#9921](https://github.com/moq-dev/moq/pull/9921))

`Getter<T>` gains a required `watch(fn)`: it calls `fn` with the current value on a microtask, then on every change. A hand-written `Getter` must add it; `getter()` still accepts a readable by shape.

#### Effect helpers take one shape, without DOM types ([#10695](https://github.com/moq-dev/moq/pull/10695))

- `effect.race(a, b)` takes an array, like the free `race` and `Promise.race`: write `effect.race([a, b])`.
- `effect.subscribe(signal, fn)` is `effect.watch(signal, fn)`.
- `Once<T>` refuses a `T` that includes `undefined`, its pending value: use `null` or another sentinel.
- `effect.event(target, type, listener)` takes any `EventTargetLike` and types the event from the target's `on<type>` handler, else as its generic `Event`; `window`'s `"error"` is an `Event`, not an `ErrorEvent`. Read the target from `event.currentTarget` or a closure instead of `this`, and pass a function, not a `{ handleEvent }` object. `effect.animate`'s callback takes a `number`.

### Auto-trait changes

None.

### Disposition

- Covered by `## Unreleased` (after the correction above): #4226, #4889, #5706, #6222, #8295.
- Covered by the Missing notes above: #8446, #8942, #9921, #9956.
- No note needed: #8671 (bundle-size change, no API), #8434 (`@moq/clock` arithmetic; no signals surface change), #8078 (test-only timer guard), #7090 (no signals API change), #6906 and #6477 (API report tooling), #4876 (dev mode removed from internals; no public API), #4032 (updated callers only).

## js/moq-boy (@moq/boy 0.4.1 and `@moq/boy/element`: retired)

### Corrections to `## Unreleased`

None.

### Missing notes

#### MoQ Boy is a demo, no longer published ([#8446](https://github.com/moq-dev/moq/pull/8446))

The `@moq/boy` npm package (with its `@moq/boy/element` entrypoint) and the `moq-boy` crate are no longer published; 0.4.1 and 0.5.28 are their last releases. The code moved to the private `demo/boy` package (the `<moq-boy>` element and viewer UI) and the unpublished `rs/moq-boy` binary that the hosted demo runs. There is no migration path: copy what you need from https://github.com/moq-dev/moq/tree/main/demo/boy and `rs/moq-boy`, or pin the last release. The Nix flake still builds the `moq-boy` package.

Place this in the cut's top-level release notes or `doc/setup/upgrade.md`, since neither package keeps a `MIGRATE.md`. The release cut also deprecates `@moq/boy` on npm, yanks or deprecates `moq-boy` on crates.io (pointing at `demo/boy`), and removes `@moq/boy`'s npm trusted-publisher entry, per #8446.

### Auto-trait changes

None.

### Disposition

- Covered by the Missing note above: #8446.
- No note needed (package retired, so its later API changes ship nowhere): #8375, #8295, #8296, #8262, #8088, #8115, #8078, #8061, #8008, #7806, #7678, #7736, #7489, #7077, #6906, #6648, #6795, #6477, #6438, #5706, #5099, #5070, #4968, #4916, #4942, #4384, #4261, #4032.

## rs/moq-room (moq-room 0.2.25: retired)

### Missing notes

#### moq-room is retired ([#8450](https://github.com/moq-dev/moq/pull/8450))

The Rust `moq-room` crate (`Room`, `Event`, `chat`, `claims`, and the path helpers) is deleted and gets no 0.22 release; 0.2.25 stays on crates.io. There is no Rust replacement: a room is a path prefix, so follow its participants with `origin::Consumer::announced` under that prefix and subscribe to each participant broadcast with moq-net and hang directly. Accept both spellings 0.2.25 did, a last segment of `camera` or `screen` with or without a `.hang` suffix, and subscribe to the path as announced. `@moq/room` remains the JavaScript room API.

### Disposition

- Covered by the Missing note above: #8450 (not a `!` PR; found in review).

## rs/moq-boy (moq-boy 0.5.28: retired)

### Corrections to `## Unreleased`

None.

### Missing notes

The js/moq-boy note "MoQ Boy is a demo, no longer published" covers this crate too; place it once.

### Auto-trait changes

None.

### Disposition

- Covered by the js/moq-boy Missing note: #8446.
- No note needed (crate retired; its CLI and config changes ship nowhere): #9967, #9979, #9923, #9848, #9900, #9720, #9362, #9251, #9150, #9151, #9054, #8964, #8938, #8961, #8852, #8638, #8772, #8747, #8220, #8372, #8276, #8266, #8247, #8269, #8115, #8121, #8008, #7806, #7607, #7678, #7736, #7873, #7652, #7489, #7027, #6994, #7172, #6783, #6648, #6464, #6633, #6653, #6517, #6454, #6054, #6132, #5677, #6060, #5930, #5907, #5941, #5771, #5715, #5664, #5560, #5146, #5083, #5087, #4904, #4916, #4942, #4384, #4032.

## js/room (@moq/room 0.2.1 -> 0.22.0)

### Corrections to `## Unreleased`

- "Members claim a viewer target from the catalog": `Connection.viewers` is a `Getter` of an optional handle, so `connection.viewers.setTarget()` does not type-check. Replace the second sentence with:
  > Override every member at once with `connection.viewers.peek()?.setTarget(target)`, or set it to `0` to send no PROBE target.
- "Turning the microphone off mutes it ([#7942](https://github.com/moq-dev/moq/pull/7942))": [#8945](https://github.com/moq-dev/moq/pull/8945) moved `microphoneEnabled` to `microphone.enabled`. Replace with:
  > ### Turning the microphone off mutes it ([#7942](https://github.com/moq-dev/moq/pull/7942))
  >
  > `local.microphone.enabled.set(false)` still releases the microphone, but the camera broadcast's audio rendition now stays enabled in the catalog, sending nothing, so listeners stay subscribed and hear the next word at once.
- "Chat events carry their send time": [#9921](https://github.com/moq-dev/moq/pull/9921) renamed `recv()` to `next()`. Replace with:
  > ### Chat reads are `next()` and carry their send time ([#6274](https://github.com/moq-dev/moq/pull/6274), [#9921](https://github.com/moq-dev/moq/pull/9921))
  >
  > `Chat.Subscriber.recv()` is `next()`, and it returns `{ value, at }` (`Timed<Chat.Event>` from `@moq/net`): `value` is the event `recv()` used to return, and `at` is its frame's timestamp. Read `(await subscriber.next())?.value` where you used the event directly. `Chat.Publisher.finish()` is `close()`.
- "`HISTORY` is a `Nano` (#5706)": [#8295](https://github.com/moq-dev/moq/pull/8295) made it a `@moq/clock` `Duration`; `Nano` and `Milli` are gone. Replace with:
  > ### `Chat.HISTORY` is a `Duration` ([#5706](https://github.com/moq-dev/moq/pull/5706), [#8295](https://github.com/moq-dev/moq/pull/8295))
  >
  > `Chat.HISTORY` is a `Duration` from `@moq/clock` (re-exported as `Clock.Duration`) instead of milliseconds. Use `Chat.HISTORY.asMillis()` where you need milliseconds.

### Missing notes

#### Dependency re-exports are gone ([#6454](https://github.com/moq-dev/moq/pull/6454))

`@moq/room` no longer re-exports the `Hang`, `Net`, `Publish`, `Signals`, and `Watch` namespaces. Import from `@moq/hang`, `@moq/net`, `@moq/publish`, `@moq/signals`, and `@moq/watch` directly, and declare them in your app's dependencies. `Clock` (`@moq/clock`) is still re-exported.

#### Metadata and path helpers move under `Metadata` and `Paths` ([#9921](https://github.com/moq-dev/moq/pull/9921))

- `consume`, `serve`, `userFields`, `PRIORITY`, `TRACK`, and the `Consumed`, `ExtendedCatalog`, `HangCatalog`, `Preview`, `TrackRef`, `User`, `UserFields`, `UserInput`, and `UserProps` types are under `Metadata`: `import { serve, Preview } from "@moq/room"` is `import { Metadata } from "@moq/room"` with `Metadata.serve` and `Metadata.Preview`.
- `broadcastPath`, `isKind`, `KIND`, `Kind`, `kindFromSegment`, `Parsed`, and `parse` are under `Paths`.
- `TRACK.chat`, `TRACK.location`, and `HangCatalog.{chat, location}` are gone. Room chat is `Chat.TRACK`; an app keeping its own `hang` catalog entries still can, since `Metadata.serve` leaves unknown keys in place.

#### `Local` groups each device's fields ([#8945](https://github.com/moq-dev/moq/pull/8945), [#9921](https://github.com/moq-dev/moq/pull/9921))

| 0.2 | 0.22 |
| --- | --- |
| `local.camera` (the broadcast) | `local.camera.broadcast` |
| `local.cameraEnabled` | `local.camera.enabled` |
| `local.webcam` | `local.camera.source` |
| `local.cameraCapture` | `local.camera.capture` |
| `local.microphone` (the source) | `local.microphone.source` |
| `local.microphoneEnabled` | `local.microphone.enabled` |
| `local.screen` (the broadcast) | `local.screen.broadcast` |
| `local.screenEnabled` | `local.screen.enabled` |
| `local.share` | `local.screen.source` |
| `local.screenCapture` | `local.screen.capture` |

`LocalProps.cameraEnabled`, `microphoneEnabled`, and `screenEnabled` are `camera: { enabled }`, `microphone: { enabled }`, and `screen: { enabled }`. These and `LocalProps.enabled` take `boolean | Signal<boolean>` instead of `GetterInit<boolean>`: pass a plain boolean, or a `Signal` you share with the app (a read-only `Getter` diverged once either side wrote).

#### `Member` takes props and exposes only what a tile draws ([#8296](https://github.com/moq-dev/moq/pull/8296), [#9921](https://github.com/moq-dev/moq/pull/9921))

`new Member(kind, path, connection)` is `new Member({ kind, path, connection })` (`MemberProps`). `member.player`, `broadcast`, `renderer`, `emitter`, and the `audio`/`video` decoders are gone: use `canvas`, `muted`, and `volume`, and read `member.video` and `member.audio`, which now hold `stats` and `timestamp` getters.

#### `Remote` follows its paths; `Room.remotes` is read-only ([#9365](https://github.com/moq-dev/moq/pull/9365), [#9921](https://github.com/moq-dev/moq/pull/9921))

`Remote.attach`, `detach`, and `empty` are gone: `RemoteProps` takes optional `camera` and `screen` (`GetterInit<Path.Valid | undefined>`), which a standalone `Remote` watches while set; `Room` feeds them itself. `Room.remotes` is a `Getter<ReadonlyMap<..>>`: copy with `new Map(room.remotes.peek())` if you need to mutate it.

### Auto-trait changes

None.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #4968, #5706, #6274, #6648, #7942, #8295.
- Covered by the Missing notes above: #6454, #8296, #8945, #9365, #9921.
- No note needed:
  - Behavior only: #9376 (a schema-failing metadata value now ends that track's subscription, keeping the last valid value), #8061 (members' video selection follows the viewer grant), #7554 (docs and on-demand defaults), #8262 (capture phases; no room API change).
  - Updated callers of `@moq/net`, `@moq/json`, `@moq/clock`, `@moq/pattern`, or `@moq/publish` changes, with no `@moq/room` API change: #9800, #9251, #9150, #9151, #9027, #8938, #8962, #8434, #8375, #8293, #8007, #7678, #7736, #7077, #7037, #6751, #6750, #6138, #6481, #6054, #6222, #5725, #5099, #5070, #4661, #4916, #4384, #4261, #4032.
  - Unchanged public behavior from internal or tooling work: #8671 (bundle size), #8078 (test timer guard), #6906 and #6477 (API report tooling).

## js/publish (@moq/publish 0.5.6 -> 0.22.0)

### Corrections to `## Unreleased`

- "`maxAge: null` is unlimited, and the catalog takes the zero default ([#7729](https://github.com/moq-dev/moq/pull/7729))": `maxAge` is a `Clock.Duration` since [#8295](https://github.com/moq-dev/moq/pull/8295), `broadcast.net` is `broadcast.out.active` since [#9921](https://github.com/moq-dev/moq/pull/9921), and [#8907](https://github.com/moq-dev/moq/pull/8907) made the catalog track advertise the media max age again, so the zero-default sentence is overturned. Replace with:
  > ### `maxAge` is a `Duration`, and `null` is unlimited ([#7729](https://github.com/moq-dev/moq/pull/7729), [#8295](https://github.com/moq-dev/moq/pull/8295))
  >
  > `Broadcast`'s `maxAge` input takes a `Clock.Duration` instead of milliseconds (`Clock.Duration.millis(n)`), or `null` for no publisher limit on its media tracks; omitted is still 30 seconds (`Container.MAX_AGE` from `@moq/hang`). With `null`, on-demand audio keeps 30 seconds of raw PCM, since raw history needs a finite bound.
  > Tracks an application creates on `broadcast.out.active` follow `@moq/net` and default to a zero max age; pass `maxAge: null` (or a window) where readers reach back for history.
- "The catalog declares `media.join.interval` and moves `clock` to `media.clock` ([#7652](https://github.com/moq-dev/moq/pull/7652))": [#8977](https://github.com/moq-dev/moq/pull/8977) moved both under a flat `sync` section, and [#8121](https://github.com/moq-dev/moq/pull/8121) renamed `keyframeInterval`, `groupDuration`, and `rendition.joinInterval` to `join`. Replace with:
  > ### The catalog declares `sync.interval` and moves `clock` to `sync.clock` ([#7652](https://github.com/moq-dev/moq/pull/7652), [#8977](https://github.com/moq-dev/moq/pull/8977))
  >
  > `Broadcast.catalog` advertises the page's wall-clock mapping as `sync.clock` instead of the root `clock`; read `catalog.sync?.clock` in a `mutate` callback.
  > When the catalog first lists a video or audio rendition, the broadcast also declares the longest group among its renditions as `sync.interval`, which an HLS or DASH export cuts its segments on.
  > The video encoder offers its `join` (2 seconds by default) and the audio encoder its `join` (100 ms by default).
  > A custom producer that wants its rendition exported sets `rendition.join` to its longest group before its config lists it.
- "`muted` and `invisible` keep capture open": the attribute is `idle` since [#8945](https://github.com/moq-dev/moq/pull/8945) (`capture` never shipped). Replace the last sentence with:
  > To release each device while it is muted or hidden, as before, set `idle="release"`.
- "`announce="never"` is gone": since [#8262](https://github.com/moq-dev/moq/pull/8262) the `announce` getter never reads `undefined`; an invalid value suspends the element like any other invalid attribute. Replace the last sentence with:
  > An element still set to `never`, or any other invalid value, throws from the property setter, and an invalid attribute suspends the element until it is corrected or removed. `announce` is `"always" | "source"`.
- "Time units come from `Clock`": `@moq/clock` has no `Milli` or other unit types since [#8295](https://github.com/moq-dev/moq/pull/8295). Replace with:
  > ### Durations and times are `Clock` types ([#6481](https://github.com/moq-dev/moq/pull/6481), [#8295](https://github.com/moq-dev/moq/pull/8295))
  >
  > `Net.Time.Milli`, `Net.Time.Micro`, and the other number units are gone. Durations are `Duration` and instants `Instant` from `@moq/clock`, which `@moq/publish` re-exports as `Clock`: pass `Clock.Duration.millis(n)` where you passed `n` milliseconds, and read `.asMillis()`. This covers `maxAge`, the encoders' `join` and `frameDuration`, and `Audio.AudioFrame.timestamp`.
- "`Broadcast.net` is read-only": overturned by [#9921](https://github.com/moq-dev/moq/pull/9921). Replace with:
  > ### `Broadcast.net` is `Broadcast.out.active` ([#6481](https://github.com/moq-dev/moq/pull/6481), [#9921](https://github.com/moq-dev/moq/pull/9921))
  >
  > `Broadcast.net` is `Broadcast.out.active`, a read-only `Getter`, and the group duration the catalog declares is `Broadcast.out.join`. `effect.get(broadcast.net)` becomes `effect.get(broadcast.out.active)`; the broadcast alone replaces the producer.
- "Tracks persist for the broadcast's life (#5068)": `broadcast.net` is `broadcast.out.active`. Replace the last sentence with:
  > A `maxAge` change, or replacing a closed rendition track, recreates `broadcast.out.active`, and registering a name under a different kind on the same network broadcast throws.

### Missing notes

#### Encoders take a `join` ([#8121](https://github.com/moq-dev/moq/pull/8121))

`Video.Config.keyframeInterval` is `join`, and `Audio.Encoder`'s `groupDuration` prop and field are `join`, each a `Clock.Duration`: `{ keyframeInterval: 2000 }` is `{ join: Clock.Duration.millis(2000) }`. A zero `join` used to keyframe every video frame or put every audio frame in its own group; it now refuses the rendition. Pass a positive duration shorter than a frame for one group per frame.

#### `Audio.Kind` drops `"auto"` ([#9000](https://github.com/moq-dev/moq/pull/9000))

`Audio.Kind` is `"voice" | "music"`, and `Audio.SourceConfig.kind` and `Audio.SampleSource.kind` are optional. Drop `kind: "auto"`, or pass a bare track.

#### Outputs are read-only, knobs are `readonly`, and internals are private ([#8088](https://github.com/moq-dev/moq/pull/8088), [#8296](https://github.com/moq-dev/moq/pull/8296), [#9921](https://github.com/moq-dev/moq/pull/9921))

- Every exported `*Output` type (`Audio.{Capture,Encoder}Output`, `Video.{Capture,Encoder}Output`, `Source.{Camera,Device,File,Microphone,Screen}Output`) declares `Getter` fields instead of `Signal`. Reads are unchanged; stop writing through them.
- Knob fields are `readonly` (still `.set()`-able, no longer replaceable): `Audio.Capture.{sampleRate, channelCount}`, `Audio.Encoder.{volume, codec, join}`, `Video.Encoder.config`, `Source.{Camera, Microphone}.constraints`, `Source.Screen.{video, audio}`, `Source.File.file`, `Source.Device.preferred`. On `<moq-publish>`, `audio`, `video`, `broadcast`, and `connection` are `readonly`.
- `CatalogProducer` is a type with only `mutate`; `serve()` and `Source.Device.capture()` are private. A hand-served catalog writes a `Json.Snapshot.Producer` of `Catalog.encode(...)`.
- `Preview.Transcode` and its `Transcode*` types are gone.
- `Audio.isSampleSource`, `Audio.normalizeSource`, `Audio.sourceKind`, `Video.isStreamTrack`, and `Video.normalizeSource` are gone: inline the one-line checks.

#### The catalog has no compressed copy ([#7046](https://github.com/moq-dev/moq/pull/7046))

A broadcast publishes only `catalog.json`, which `@moq/net` compresses on the wire; `catalog.json.z` and `Broadcast.CATALOG_TRACK_COMPRESSED` are gone. Readers from this release subscribe to `catalog.json`.

#### Rendition stats use hang's types ([#8263](https://github.com/moq-dev/moq/pull/8263))

`Video.Stats` and `Audio.Stats` are type aliases derived from `@moq/hang`'s `Stats.RenditionInput`, with the same fields. Code that only reads them needs no change.

### Auto-trait changes

None.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #4915, #4919, #5068, #6481, #6761, #6904, #7157, #7652, #7729, #7881, #7942, #8262, #8295, #8907, #8945, #8977, #6624 (`aac` `Level`, video refresh).
- Covered by the Missing notes above: #7046, #8088, #8121, #8263, #8296, #9000, #9921.
- No note needed:
  - Additive: #7222 (stats and feedback reporting), #7238 (`onDemand` was not a 0.5 input), #7725 (retained audio across a stop), #6522 (drops the unreleased `linger` input; no 0.5 surface), #7035 (catalog validation matches Rust; the element's attribute union only reordered).
  - Unreleased API only: #7257 (`Rendition` was always obtained from `broadcast.video()`/`audio()`/`text()`), #9956 (`@moq/obs` and `@moq/signals/react` only), #8942 (`@moq/signals` semantics; publish callers updated), #8956 (no publish surface).
  - Behavior only, described in the entries above: #4184 (`Video.Encoder.cut()` added), #4141 (container producer rename internal to `@moq/hang`).
  - Updated callers of `@moq/net`, `@moq/hang`, `@moq/json`, or `@moq/clock` changes, with no `@moq/publish` API change: #9924, #9848, #9720, #9490, #9409, #9316, #9265, #9150, #9054, #9027, #8938, #8434, #8266, #7806, #7736, #7860, #7681, #7476, #7597, #7489, #7173, #6783, #6753, #6751, #6750, #6795, #6517, #6453, #6595, #6054, #6222, #6151, #5930, #5725, #5806, #5706, #5429, #5099, #5070, #4968, #4917, #4942, #4889, `8c62e88b27`, #4032.
  - Unchanged public behavior from internal or tooling work: #8671 (bundle size), #8078 (test timer guard), #6906 and #6477 (API report tooling).

## js/watch (@moq/watch 0.6.6 -> 0.22.0)

### Corrections to `## Unreleased`

- "Element reflection and invalid configuration": [#8088](https://github.com/moq-dev/moq/pull/8088) also made `connection`, `emitter`, `text`, and `textRenderer` `readonly`. Replace the `readonly` sentence with:
  > `broadcast`, `connection`, `video`, `audio`, `emitter`, `renderer`, `sync`, `text`, and `textRenderer` are TypeScript `readonly` fields.
- "Player inputs and `<moq-watch>` controls nest by media kind": `buffer` is `lookahead` since [#8057](https://github.com/moq-dev/moq/pull/8057). Replace the "stay flat" sentence with:
  > `paused`, `delay`, and `lookahead` (formerly `buffer`) stay flat, as do the element's attributes and their properties (`el.muted`, `el.captions`, ...).
- "`Sync` drops its duplicate and decoder-only surface": `Sync.now()` returns a `Duration` since [#8295](https://github.com/moq-dev/moq/pull/8295), and `buffer` is `lookahead`. Replace `` `Sync.now()` returns `Milli | undefined`. `` with `` `Sync.now()` returns `Clock.Duration | undefined`. ``, and the last sentence's "use `follow`, `delay`, and `buffer`" with "use `follow`, `delay`, and `lookahead`".
- "Time units come from `Clock`": `@moq/clock` has no `Milli` or other unit types since [#8295](https://github.com/moq-dev/moq/pull/8295). Replace with:
  > ### Durations and times are `Clock` types ([#6481](https://github.com/moq-dev/moq/pull/6481), [#8295](https://github.com/moq-dev/moq/pull/8295))
  >
  > `Net.Time.Milli` and the other number units are gone. Durations are `Duration` and instants `Instant` from `@moq/clock`, which `@moq/watch` re-exports as `Clock`: pass `Clock.Duration.millis(n)` where you passed `n` milliseconds, and read `.asMillis()`.
  > This covers a numeric `Delay` (`el.delay`, `controls.delay`, the `delay` input), `lookahead`, `Sync.now()`, and every `timestamp`, `delay`, and `maxDelay` output. The `delay` and `lookahead` attributes take duration strings such as `"500ms"` or `"30s"`.
- "A newer catalog reports `unsupported`": `"error"` is new in this release too. Replace the last sentence with:
  > It is separate from `"error"`, also new, which reports an origin refusal through `Broadcast.out.error`.
- "`"auto"` delay is measured (#4162)": `Sync.out.jitter` is gone (see the `Sync` entry). Replace the last two sentences with:
  > A `Duration` `delay` is taken literally instead of having the rendition's own delay added on top, and `"auto"` with no decoder registered resolves to 0 instead of 100 ms.

### Missing notes

#### `buffer` is `lookahead` ([#8057](https://github.com/moq-dev/moq/pull/8057))

Rename `buffer` to `lookahead` on `<moq-watch>` (attribute, property, `controls`), `new Player({...})`, `player.in`, and `new Sync({...})`: `<moq-watch buffer="30s">` is `<moq-watch lookahead="30s">`, and `el.buffer = 30_000` is `el.lookahead = Clock.Duration.secs(30)`. A `buffer` attribute suspends the element until it is removed.

#### `<moq-watch>.player` and the plumbing outputs are gone ([#8296](https://github.com/moq-dev/moq/pull/8296))

- `el.player.X` is `el.X`: the element exposes the same `broadcast`, `video`, `audio`, `emitter`, `renderer`, `sync`, `text`, and `textRenderer`.
- `Video.Renderer.out.frame` is gone: read `out.timestamp`. `Video.Decoder.out.frame` is gone: test `out.timestamp !== undefined`.
- `Video.Decoder.out.jitter` and `Audio.Source.out.jitter` are gone, with no replacement; read `Sync.out.delay` for the playout delay.

#### Decoder support checks are gone ([#8956](https://github.com/moq-dev/moq/pull/8956))

`Video.Decoder.supported`, `Audio.Decoder.supported`, `Video.Supported`, and `Audio.Supported` are removed, and `Video.Source` and `Audio.Source` no longer take `supported`: delete the prop. Sources always use the WebCodecs probe, with the libav fallback for audio. `Sync.out.reference` is gone too.

#### Outputs are read-only, and smaller renames ([#9921](https://github.com/moq-dev/moq/pull/9921))

- Every `*Output` type (`BroadcastOutput`, `SyncOutput`, `Audio.{Decoder,Emitter,Source}Output`, `Video.{Decoder,Source}Output`, `Text.SourceOutput`) declares `Getter` fields instead of `Signal`. Reads are unchanged; stop writing through them.
- `Audio.Emitter.source` and `Audio.EmitterProps.source` are `decoder`: `new Audio.Emitter({ source: decoder })` is `new Audio.Emitter({ decoder })`.
- `Video.Stats.frameCount` is `frames`, and `Video.Stats.bytesReceived` and `Audio.Stats.bytesReceived` are `bytes`. Both `Stats` gain required fields (`late`, `errors`, `stalls`, `stalled`, ...), which matters only to code that builds one ([#7222](https://github.com/moq-dev/moq/pull/7222)).
- `<moq-watch>`'s `catalog` getter returns the catalog assigned for `"manual"` mode, matching its setter. Read the catalog being played from `el.broadcast.out.catalog`.
- `parseCatalogFormat` is gone from `@moq/watch/element`; set the `catalog-format` attribute or `catalogFormat` property and let the element validate it.
- `Text` exports only `Renderer`, `Source`, `renderable`, and their types.

#### The broadcast status adds `"connecting"` and `"error"` ([#8488](https://github.com/moq-dev/moq/pull/8488))

`Status` (`Broadcast.out.status`) is `"connecting" | "offline" | "loading" | "live" | "error" | "unsupported"`, and starts as `"connecting"`. Add arms to a `switch` over it: treat `"connecting"` (no session) as unknown rather than ended, and `"error"` as a refusal whose reason is in `Broadcast.out.error`.

#### The `hangz` catalog format is gone ([#7046](https://github.com/moq-dev/moq/pull/7046))

`CATALOG_FORMATS` is `["hang", "msf", "manual"]`. Replace `catalog-format="hangz"` with `"hang"`; `@moq/net` compresses `catalog.json` on the wire.

#### `probe` gives way to the viewer grant ([#8061](https://github.com/moq-dev/moq/pull/8061))

`PlayerInput.probe` is gone: pass `viewer: { viewers: connection.viewers }` (see "Players claim a viewer target from the catalog"). `Video.SourceInput.probe` is `rate`, the receive rate in bits per second video may spend; to select from the whole connection estimate as before, derive it: `new Signals.Derived([connection.probe], (p) => p?.estimatedRecvRate)`. An unknown rate now holds the last selection instead of jumping to the best rendition.

### Auto-trait changes

None.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #4915, #4917, #5706, #5806, #5995, #6151, #6219, #6438, #6481, #6595 (the measured `"auto"` delay), #6895, #6904, #7189, #7942, #8088, #8295.
- Covered by the Missing notes above: #7046, #7222, #8057, #8061, #8296, #8488, #8956, #9921.
- No note needed:
  - Additive: #9088 (`video-priority`/`audio-priority` and `priority` inputs), #7557 (`Origin.Reader` has `Origin.Table`'s shape), #7943 (`Broadcast.include` added; `contribution` never shipped).
  - Unreleased API only: #9196 (`anchor`), #8461, #5311, and #7257 (`Arrival`/`arrivals()`, added, privatized, and removed after 0.6), #9956 (`@moq/obs` and `@moq/signals/react` only), #8942 (`@moq/signals` semantics; watch callers updated), #8262 and #8263 (publish-side).
  - Behavior only: #8722 (audio follows the clock by its lag), #8588 (one 10 s playout ceiling), #6525 (audio plays through the postMessage ring), #7498 (prototype-named text IDs), #9807 (a sibling rendition is offered whatever identity serves it), #8984 (an audio hole is waited for the playout delay).
  - Updated callers of `@moq/net`, `@moq/hang`, `@moq/json`, `@moq/clock`, or `@moq/pattern` changes, with no `@moq/watch` API change: #9924, #9848, #9800, #9719, #9553, #9720, #9409, #9316, #9265, #9251, #9150, #9151, #9054, #9027, #8955, #8938, #8960, #8638, #8434, #8375, #8366, #8292, #8266, #8063, #7806, #7678, #7736, #7729, #7753, #7681, #7476, #7597, #7489, #7311, #7266, #7077, #7173, #6648, #6753, #6752, #6751, #6750, #6827, #6795, #6496, #6054, #6222, #5678, #5466, #5288, #5314, #5099, #5087, #5070, #4826, #4968, #4916, #4384, #4261, #4032.
  - Unchanged public behavior from internal or tooling work: #8671 (bundle size), #8078 (test timer guard), #6906 and #6477 (API report tooling).

## js/video (@moq/video, private)

Never published: [#10683](https://github.com/moq-dev/moq/pull/10683) makes it a private package that `@moq/watch` and `@moq/publish` bundle, so no `MIGRATE.md` note. `Video.Backend` and `Video.Canvas` reach `@moq/watch` users as new re-exports (additive).

### Corrections to `## Unreleased`

None.

### Missing notes

None.

### Auto-trait changes

None.

### Disposition

- No note needed (unpublished): #9921, #8296, #8078, #6906, #6477, #6481.

## js/obs (@moq/obs unpublished -> 0.22.0)

First publish; no `MIGRATE.md` note.

### Corrections to `## Unreleased`

None.

### Missing notes

None.

### Auto-trait changes

None.

### Disposition

- No note needed (unpublished): #9956, #9921, #8945.

## js/libav (@moq/libav unpublished -> 0.22.0)

First publish; no `MIGRATE.md` note.

### Corrections to `## Unreleased`

None.

### Missing notes

None.

### Auto-trait changes

None.

### Disposition

- No note needed (unpublished): #6906, #6477.

## js/ui (@moq/ui, private)

`private: true`, never published; bundled into the watch and publish overlays.

### Corrections to `## Unreleased`

None.

### Missing notes

None.

### Auto-trait changes

None.

### Disposition

- No note needed (private, unpublished): #9921, #8296, #8088, #8078, #6906, #6477.

## Decisions

Decided 2026-12-01 (maintainer, /quest-run); the [delta pass](/quest/m3/release/migrate-audit.md) records each.

- The moq-video `decode::Consumer` `Sync` loss ([#8857](https://github.com/moq-dev/moq/pull/8857)) is accidental and restored by [#10183](https://github.com/moq-dev/moq/pull/10183).
- The unwind-safety losses in moq-audio and moq-transcode are documented, not restored, with the notes above.

## Notes for the cut

- The brief's skip list is stale: #9919, #9920, #9923, #9924, #9930, #9956, #9967, #9970, #9979, and #9996 are all merged on HEAD (`18ec1af051`), so this file dispositions them as landed (including `@moq/signals/react`'s removal by #9956).
- moq-audio, moq-video, and moq-transcode: the 0.0.27 -> 0.1.0 train shipped 2026-09-24 on `release`, before the merge base `d0b086e71b`, and 0.1.10 through 0.1.24 changed no source in these crates. No published version between the merge base and 0.1.24 broke API, so `## Unreleased` diffs cleanly against 0.1.24 and no transition section is needed.
- moq-vaapi: the `_VAImage`/`_VAImageFormat` "lost `Send`" report is a cargo-semver-checks false positive from #8921 hiding the underscore names behind aliases.
- `moq-opus` and `kopus` were never published; Opus first published as `kodecs-opus` 0.1.0 from moq-dev/kodecs, so none needs a note.
- `@moq/obs` and `@moq/libav` are first publishes; `@moq/ui`, `@moq/video`, and `@moq/browser` are private ([#10683](https://github.com/moq-dev/moq/pull/10683)).
- The MoQ Boy retirement note has no `MIGRATE.md` to live in: put it in the cut's top-level release notes or `doc/setup/upgrade.md`. The cut also deprecates `@moq/boy` on npm, yanks or deprecates `moq-boy` on crates.io, and removes `@moq/boy`'s trusted-publisher entry.
- BREAKING.md's #8977 instruction rewrites the publish #7652 entry; the js/publish correction follows it.
- Three breaks have no PR number and are dispositioned by commit: `fd114eb41f` (moq-video `Control::cut`), `8e7e612d3e` (capture handles), `8c62e88b27` (track demand via `demand()`).
- The watch `"error"` status came from `50d89595fd`, which has no entry in the break list; it is folded into the #8488 note.
