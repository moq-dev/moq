# Migrating moq-audio

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### `encode::Producer::finish` returns `Hold`

`encode::Producer::finish(self)` now returns `Result<Option<moq_mux::Hold>, Error>` instead of a
`Finished` wrapper. Keep every returned `Hold` for as long as its track should stay available:
dropping it releases the track. `None` means catalog history owns the track until eviction, so keep
the catalog producer alive for that history. A track with a known end usually returns `None`, but
one whose catalog closed or whose rendition was removed returns a `Hold` too. Read `track_name()` for the stable
catalog key and `demand().name()` for the current physical track before calling `finish` if the
caller needs them.

## 0.1 -> 0.22

### Capture is one producer with independent consumers ([#8269](https://github.com/moq-dev/moq/pull/8269), [#10597](https://github.com/moq-dev/moq/pull/10597), [#10687](https://github.com/moq-dev/moq/pull/10687))

Opening the device and publishing it are now separate. Open the device once with `capture::Producer::open(config).await?`, take a `capture::Consumer` per destination with `capture.consume()`, and drive `capture.run()` alongside the publish drivers. `encode::PublicationOptions` is `encode::Capture`: build it with `encode::Capture::new(consumer)` and set `encode` and `on_demand`. Its `capture: capture::Config` field is now the consumer, and its `clock` field is gone: samples are stamped on `catalog.clock()`.

`encode::publish_capture(broadcast, catalog, capture)` is a plain fn returning `Result<(Publication, Driver), Error>`, replacing both the old `async` `publish_capture` and `Publication::new`:

```rust
let capture = moq_audio::capture::Producer::open(moq_audio::capture::Config::default()).await?;
let mut options = moq_audio::encode::Capture::new(capture.consume());
options.encode = encode_options;
let (publication, driver) = moq_audio::encode::publish_capture(broadcast, catalog, options)?;
tokio::try_join!(capture.run(), driver.run())?;
```

- `Publication::{start, stop, replace}` are gone. Drop the `Driver` to stop, which drops the track unfinished. To switch input, publish a new consumer as a new track; subscribers follow it through the catalog.
- `Driver<E>` has no type parameter.
- `Status::Stopped` is gone, `Status::Failed` is `Failed(Error)`, and `Status::Cancelled` is new (the `Driver` or its `run` future was dropped). `State::failure()` is gone and `State::status()` returns `&Status`; `Status` is no longer `Copy` or `Eq`, so compare with `matches!`.
- `Capture::on_demand` (default `false`) encodes continuously, where 0.1 encoded only while subscribed. Set it `true` for 0.1's behavior: the microphone stays open, raw audio is retained up to the track's `max_age`, and each subscriber encodes the retained past before continuing live. No mode closes the device between subscribers any more.
- A capture failure is terminal: the driver sets `Status::Failed`, drops the track unfinished at once (discarding retained audio), and returns the failure. There is no automatic reopen; open a new capture and publish again. Dropping the capture producer stops every consumer; dropping one consumer leaves the others running.
- Device channel counts above stereo are `Layout::Discrete`, since a microphone array declares no speaker positions. `publish_capture` refuses such a consumer under the default stereo config (and Opus in any config): request mono or stereo through `capture::Config::channels`, or set `encode.config.layout` to that same `Layout::Discrete` for a codec that carries it.

### `encode::Settings` is `encode::Config`, and codec choice is `Backend` ([#6517](https://github.com/moq-dev/moq/pull/6517), [#9000](https://github.com/moq-dev/moq/pull/9000))

- `encode::Settings` is `encode::Config`: `Options::settings` is `Options::config`, `Encoder::new(&config)`, and `Encoder::settings()` is `config()`.
- `encode::Kind` is `encode::Backend` (`Auto`, `Software`) on `Config::backend`; `Kind::Named` is gone. `config.kind = Kind::Software` becomes `config.backend = Backend::Software`.
- `encode::Kind` is now the content hint `Voice` or `Music` on `Config::kind: Option<Kind>` (default `None`, the old tuning).
- `Config::dtx` is gone. Set `kind = Some(Kind::Voice)` for speech: that turns on DTX, and a `Producer` then publishes nothing while the talker is silent, declaring each pause as an end.
- `decode::Kind` is `decode::Backend`, `decode::Config::kind` is `backend`, and `Named` is gone.

### `encode::Producer` has no type parameter, and `finish` returns `Finished` ([#6398](https://github.com/moq-dev/moq/pull/6398), [#8395](https://github.com/moq-dev/moq/pull/8395))

`encode::Producer<E>` is `encode::Producer`; `Producer::new` stays generic over the catalog it takes, so only named types change.
`Producer::finish(&mut self)` is `finish(self) -> Result<encode::Finished, Error>`. Hold the `Finished` (it keeps `track_name` and `demand`) as long as you held the producer; a producer kept in a field moves out with `Option::take`.

`Producer::abort(err)` is gone. Drop the producer to end the track unfinished; nothing can attach an error to an accepted track any more. Dropping a `Finished` releases a track that already ended cleanly.

### Codecs return zero or more outputs ([#8270](https://github.com/moq-dev/moq/pull/8270))

`encode::Encoder::encode` and `decode::Decoder::decode` return `Result<(), Error>`. Pull the outputs with `receive`, and call `flush` after the last input:

```rust
encoder.encode(&pcm)?;
while let Some(encoded) = encoder.receive()? {
    // publish encoded
}

decoder.decode(&payload)?;
while let Some(decoded) = decoder.receive()? {
    // play decoded
}
```

### `decode::Options::max_age` is `delay`, with `estimate` ([#4917](https://github.com/moq-dev/moq/pull/4917), [#7311](https://github.com/moq-dev/moq/pull/7311))

`decode::Options::max_age: Duration` is `delay: decode::Delay` (`moq_mux::container::Delay`) plus `estimate: bool`. Set `delay.max = Some(max_age)`; `None` keeps groups as long as the publisher does. `delay.min` is the playout delay, where a cold join starts. `estimate` (default `true`) measures the playout delay from arrivals, never below `delay.min`; `false` holds exactly `delay.min`. `decode::Consumer::max_age()` is `max_delay()`, and `set_max_delay` moves it while reading.

### Decoded reads carry gaps and encoder ends ([#5687](https://github.com/moq-dev/moq/pull/5687), [#6475](https://github.com/moq-dev/moq/pull/6475))

`decode::Consumer::read()` returns `decode::Read` events instead of bare frames: `Frame(frame)`, `Gap { timestamp, duration, .. }` for lost media (`duration` is a `std::time::Duration`), and `End { end, .. }` where the publisher stopped its encoder; `None` still means the track is finished. `Read` and both struct variants are `#[non_exhaustive]`: add `..` to the patterns and a wildcard arm.
Frames after an `End` that start before `end` are the stopped encoder's final PCM; the first at or past it comes from a fresh encoder.
Play `Read::Frame(frame)` as before, restart playback after a `Gap`, and expect the end of the current timeline at `End`.

### Consumer decoder setup refusals are typed ([#7730](https://github.com/moq-dev/moq/pull/7730))

`decode::Consumer::new` reports `Error::UnsupportedConfig` for a codec, layout, or description it refuses, where `decode::Decoder::new` reports `Error::Unsupported`. Codec faults, an output sample rate of zero, and subscription conditions such as a playout delay beyond the track's retention keep their own errors.

A libopus allocation, internal, or state failure is the new `Error::Codec` instead of `Error::Unsupported`, which now means only a configuration libopus refuses. When several decoder backends fail, a fault is reported instead of being folded into `Unsupported`.

### The `aac` and `aec` features are gone ([#8851](https://github.com/moq-dev/moq/pull/8851))

AAC decode and the echo canceller always compile. Delete `aac` from your `features` list (a `default-features = false` meant to drop it no longer trims anything). Replace `aec` with `capture` and `playback`, which `playback::Engine::canceller` needs; the `aec` module itself is always available for caller-supplied PCM.

### Playback follows a changing latency with received-audio stretch ([#7856](https://github.com/moq-dev/moq/pull/7856), [#8588](https://github.com/moq-dev/moq/pull/8588))

`Sink::set_latency(duration)?` updates the device callback's playout target without replacing the sink. The duration must be non-zero, fit the current ring (the target at the last device open or rebuild plus three seconds, less a 30 ms window), and stay within `moq_mux::container::DELAY_MAX`. Existing callers need no change: sinks stretch toward `Input::latency` by default. `buffered()` includes output staged by the stretcher, and the new `Sink::finish()` returns a `Drain` that plays it out. Missing input still plays silence; this adds no packet loss concealment.

`playback::Input::LATENCY_MAX` is gone. Use `moq_mux::container::DELAY_MAX`, the same 10 s ceiling.

### Playback fills a declared silence with comfort noise ([#8010](https://github.com/moq-dev/moq/pull/8010), [#8916](https://github.com/moq-dev/moq/pull/8916))

`Sink::silence()` declares that the audio written so far is followed by a silence its publisher announced, such as a push-to-talk mute: once it has played, the sink plays comfort noise rather than running dry, and the `Observer` counts no gap. `Sink::resume()` starts the next utterance with the next write, one latency out, as a new sink's first write would. Call `silence()` at the decoder's `decode::Read::End`, keep writing the frames that start before its `end`, and call `resume()` before the first frame at or past `end`. Existing callers need no change.

### Volume and peak are on the sink's `Control` ([#8269](https://github.com/moq-dev/moq/pull/8269))

`playback::Sink::{set_volume, volume, peak}` are gone. Call them on `sink.control()`, which already had them.

### `Layout::Discrete` holds a `NonZeroU32`, and `Frame::new` takes the timestamp first ([#9923](https://github.com/moq-dev/moq/pull/9923))

`Layout::Discrete(n)` is `Layout::Discrete(NonZeroU32::new(n).ok_or(..)?)`, or use `Layout::from_channels(n)?`. `Frame::new(data, timestamp)` is `Frame::new(timestamp, data)`.

### `Format::is_planar` and `Format::is_float` are gone ([#8461](https://github.com/moq-dev/moq/pull/8461))

Match the variants instead: `U8Planar | S16Planar | S32Planar | F32Planar` for planar, `F32 | F32Planar` for float.

### Devices are `#[non_exhaustive]` ([#9797](https://github.com/moq-dev/moq/pull/9797))

`playback::Device` and `capture::Device` cannot be built with a struct literal; only `playback::devices()` and `capture::devices()` return them. Add `..` when destructuring one.

### `Level` is at the crate root ([#6797](https://github.com/moq-dev/moq/pull/6797))

`encode::Level` is `moq_audio::Level`.

### `reset_epoch` is `reanchor` ([#5146](https://github.com/moq-dev/moq/pull/5146))

`encode::Producer::reset_epoch()` is `reanchor()`: "epoch" means only the publisher epoch.

### `Sink` and `Status` are no longer unwind-safe ([#4624](https://github.com/moq-dev/moq/pull/4624), [#8269](https://github.com/moq-dev/moq/pull/8269))

`playback::Sink` is no longer `UnwindSafe` or `RefUnwindSafe`, since it holds its drain's receiver, and neither is `encode::Status`, since it carries the failure.
Wrap a closure that captures one in `std::panic::AssertUnwindSafe` before `catch_unwind`.
