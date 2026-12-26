# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.12](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.11...moq-audio-v0.22.12) - 2026-12-26

### Added

- *(cli)* structured play metrics, mono audio files, and audio kind for raw imports ([#13975](https://github.com/moq-dev/moq/pull/13975))
- *(audio)* per-app audio capture on macOS ([#13381](https://github.com/moq-dev/moq/pull/13381))
- *(audio)* encode AAC-LC and decode HE-AAC in software ([#13004](https://github.com/moq-dev/moq/pull/13004))
- *(watch)* buffer early native playback with bounded lookahead ([#12740](https://github.com/moq-dev/moq/pull/12740))

### Fixed

- *(video,audio)* disable default features on Apple objc2 bindings ([#14107](https://github.com/moq-dev/moq/pull/14107))
- *(audio)* start automatic playout at 40 ms and honor short fixed delays for pulled PCM ([#13912](https://github.com/moq-dev/moq/pull/13912))
- *(audio)* anchor the fake playout device's clock when its ring opens ([#13686](https://github.com/moq-dev/moq/pull/13686))
- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))
- *(watch)* play a burst from its opening when joining with lookahead ([#13400](https://github.com/moq-dev/moq/pull/13400))
- *(audio)* join the terminal flush to the open group ([#13375](https://github.com/moq-dev/moq/pull/13375))
- *(watch)* ease native video onto higher playout delays ([#12998](https://github.com/moq-dev/moq/pull/12998))
- *(watch)* count Safari's output latency in lip sync, and check real devices ([#12847](https://github.com/moq-dev/moq/pull/12847))
- *(audio)* drop the first packet's warmup when the initial skip arrives late ([#12840](https://github.com/moq-dev/moq/pull/12840))
- *(sync)* preserve the video jitter buffer when audio arrives earlier ([#12702](https://github.com/moq-dev/moq/pull/12702))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- Consolidate tests in moq-audio, moq-video, moq-transcode, and moq-gst ([#13932](https://github.com/moq-dev/moq/pull/13932))
- Bounded automatic playback delay in Rust and CLI ([#14000](https://github.com/moq-dev/moq/pull/14000))
- *(dev)* optimize hot test deps, drop a second windows crate, narrow the js install key ([#13889](https://github.com/moq-dev/moq/pull/13889))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- streamline documentation and add auth, hosting, media, robotics, and framework guides ([#12752](https://github.com/moq-dev/moq/pull/12752))
- Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish ([#12313](https://github.com/moq-dev/moq/pull/12313))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- *(media)* replay audio and video decode lifecycles with klaw ([#12723](https://github.com/moq-dev/moq/pull/12723))

- `playout::Observation` counts `underruns` and `accelerated`, the audio time-stretching removed to catch up, and `playback::Stats` counts `accelerated` per sink. A `playout::Sink` reports what it drops and speeds up through `skips`, `trimmed`, and `accelerated`, which default to none.
- A `playout::Mix` channel counts underruns, skips, and trims, which reach the observer and playout feedback as a device's do.
- `decode` plays AAC-LC up to 7.1 and HE-AAC v1 and v2 signaled in the AudioSpecificConfig on every host through `oxideav-aac`, a pure-Rust codec, where no platform decoder opens them (Linux), instead of refusing them. HE-AAC decodes at its full output rate. Mono and stereo AAC-LC stays on symphonia, which still plays only the core of HE-AAC signaled in band alone.
- `decode` plays AC-3 and E-AC-3 on every host through `oxideav-ac3`, a pure-Rust decoder, where no platform decoder opens them (Linux, Windows without a Dolby decoder), so `moq play` and `moq-transcode` take broadcast MPEG-TS and RTMP Dolby audio there. A catalog of one to six channels at a Dolby rate opens; each packet is one presentation period, whose program syncframe decodes and whose dependent substreams are skipped, and its speakers are mixed into the layout the catalog's channel count names, so a 3/0 program plays in a three-channel track. A packet that is not one intact period, or whose program syncframe fails its CRC or runs at another rate, is refused alone.
- `playout::Config::default()` time-stretches by the new `playout::DEFAULT_STRETCH` (200 ms), as `moq play` and `@moq/watch` do. Set `stretch` to zero to play received audio unaltered.
- `encode::Capture::new` sets `on_demand`, so a capture publication retains raw PCM up to `max_age` and reports `Waiting` until a subscriber arrives. Set `on_demand = false` to encode for the whole publish.
- `encode::Publication::finish` ends a capture track cleanly: the driver publishes what it holds, including retained history, finishes the track, sets `Status::Ended`, and `Driver::run` returns `Ok(())`, leaving the shared capture running. `encode::Publication::stats` returns a cumulative `encode::Stats` snapshot of buffers read, packets and bytes written, input samples lost before encoding, and the newest packet's timestamp and wall write time (`encode::PacketWrite`).
- `encode::Codec::Aac` encodes through the platform's AAC-LC encoder, or in software through `oxideav-aac` on hosts without one, such as Linux. On macOS and iOS, AudioToolbox encodes mono, stereo, 3.0, 4.0, 5.0, 5.1, and 7.1, refuses 6.1, and rounds a requested bitrate to one it encodes, which `Encoder::bitrate` and the catalog report. On Windows, Media Foundation encodes mono, stereo, or 5.1; a sample rate, layout, or bitrate outside its table is refused at construction, naming what it offers, and an unset bitrate takes the lowest offered at or above 64 kbps per channel. The software encoder takes the same layouts as AudioToolbox at the standard rates from 8 to 96 kHz, defaults to 64 kbps per channel, retunes live, and caps a bitrate at the 6144 bits per channel a decoder must buffer. The AudioSpecificConfig cannot declare the encoder's priming (2112 samples on AudioToolbox, none on Media Foundation, 1024 in software), so `encode::Producer` stamps each packet that much earlier, and a caller of `encode::Encoder` publishing packets itself does the same. Where that priming would start before zero or before the previous timeline's end, the whole timeline starts up to the delay later, rather than stacking priming packets on one timestamp.
- `encode::Encoder::flush` on AAC drops the encoder's priming's worth of input, the last 2112 samples on AudioToolbox or 1024 in software, and primes again from the next frame, so a `finish` right after it pads nothing.
- The AudioToolbox decoder reads AAC channelConfiguration 7 as 7.1 with fronts, sides, and backs, as FFmpeg does.
- PCM `encode::Config::frame_duration` must be at least a microsecond, the unit packets are stamped in.
- `capture::Source::App` and `capture::apps` work on macOS through ScreenCaptureKit, with the Screen Recording permission. An application is named by its bundle identifier, as `moq-video` names it. Every copy running when capture opens is mixed in, and capture ends when the last of them exits.
- `capture::Source::System`, `capture::Source::App`, and `capture::apps` work on Linux with the `pipewire` feature. System audio records the default output's monitor, following the user to another output; unlike macOS and Windows it includes this process. An application is named by its Flatpak app id or its executable's path. Every running copy of it is one application (unlike Windows, which refuses a second copy): each playback stream they and the processes they started open is mixed in as they come and go, and capture ends when the last copy exits. All Wine and Proton programs share one id, the preloader's path. The `pipewire` feature now also links the `pipewire` crate, which cpal's PipeWire host already did.
- `encode::Producer::discontinuity` publishes the samples it holds before marking the break, as `finish` does, rather than dropping them, so a clip that ends while its source stays live keeps its last partial frame and the codec's lookahead. The next frame anchors after the flushed audio.
- `playout::Playout` plays a decoded track on a shared `moq_mux::sync` clock, as `moq play` does, into a `bus::Bus` through `playout::Mix`, a `playback::Engine` (with `playback`), or any `playout::Output`, steered by a `playout::Control` and read through a `playout::Observer`.
- `playback::Engine` no longer rebuilds its output after a burst of errors cpal can't classify while the stream keeps playing; it rebuilds only a stream that completes no callback for 500 ms after one. ALSA over PulseAudio reports thousands of transient `EIO`s at onset and after an underrun, which restarted the output, sometimes repeatedly, and delayed the first audio or a switch.
- A playback sink that joins its clock by skipping through its startup silence no longer snaps again on the next device callback, which clicked about 10 ms after onset or a switch.
- `Bus::tap` reads one source's own samples as `bus::Block`s stamped on the bus clock, as they enter the bus before the strip's sync delay, pan, gain, and mute, so a caller can time an event in that source (such as a clap, to calibrate `Strip::set_delay`). A tap that falls behind skips as a mix's `Reader` does; a source with no tap costs nothing extra.
- `encode::Publication::set_muted` mutes a capture publication without ending
  its track. The track declares an end, as a voice encode's pause does, so
  players stay subscribed and fill the pause with comfort noise. A buffer is
  skipped, neither encoded nor retained, when its first sample's capture
  instant falls in the mute, even when the capture hands it over after the
  unmute; one that straddles the unmute is skipped whole. That instant is an
  estimate that can run late (by a callback's delivery delay on cpal, and by
  the whole delivery delay for a buffer without a usable host capture time),
  so the first buffer published after an unmute can open with up to that much
  audio from before it. `Publication::level` keeps measuring the input while
  muted.
- Capture audio without a usable host capture time (macOS system audio, a cpal
  callback whose timestamp can't be placed, a WASAPI timestamp error) is
  placed to end when the source receives it, rather than stamped when the
  encode reads it. WASAPI packets that queued while the capture thread was
  late are placed one behind another. A cpal callback whose host capture mark
  falls nearer the callback than the buffer is long is likewise placed to end
  no later than its arrival.
- A microphone buffer with echo cancellation on is stamped at the capture
  instant of the audio it carries, rather than up to 10 ms late: the canceller
  hands back a partial frame it held from the previous callback.
- `encode::Producer::discontinuity` bounds the open group where its last packet
  ends before the marker, as a voice encode's pause does.
- `encode::Options::clock` takes an `encode::Clock`: `Host` gives an
  application running its own capture loop the same drift correction as
  `publish_capture`, with `Producer::new` or `Producer::requested` and each
  buffer stamped with its capture time on the host clock, and needs no
  `capture` feature. `Samples`, the default, advances by the sample count.

## [0.22.11](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.10...moq-audio-v0.22.11) - 2026-12-26

### Other

- updated the following local packages: hang, moq-mux

## [0.22.10](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.9...moq-audio-v0.22.10) - 2026-12-25

### Other

- updated the following local packages: moq-mux

## [0.22.9](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.8...moq-audio-v0.22.9) - 2026-12-24

### Other

- update Cargo.toml dependencies

## [0.22.8](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.7...moq-audio-v0.22.8) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net, hang, moq-mux

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.6...moq-audio-v0.22.7) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.5...moq-audio-v0.22.6) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.4...moq-audio-v0.22.5) - 2026-12-20

- `decode` plays AC-3 and E-AC-3 on every host through `oxideav-ac3`, a pure-Rust decoder, where no platform decoder opens them (Linux, Windows without a Dolby decoder), so `moq play` and `moq-transcode` take broadcast MPEG-TS and RTMP Dolby audio there. A catalog of one to six channels at a Dolby rate opens; each packet is one presentation period, whose program syncframe decodes and whose dependent substreams are skipped, and its speakers are mixed into the layout the catalog's channel count names, so a 3/0 program plays in a three-channel track. A packet that is not one intact period, or whose program syncframe fails its CRC or runs at another rate, is refused alone.
- `playout::Config::default()` time-stretches by the new `playout::DEFAULT_STRETCH` (200 ms), as `moq play` and `@moq/watch` do. Set `stretch` to zero to play received audio unaltered.
- `encode::Capture::new` sets `on_demand`, so a capture publication retains raw PCM up to `max_age` and reports `Waiting` until a subscriber arrives. Set `on_demand = false` to encode for the whole publish.
- `encode::Publication::finish` ends a capture track cleanly: the driver publishes what it holds, including retained history, finishes the track, sets `Status::Ended`, and `Driver::run` returns `Ok(())`, leaving the shared capture running. `encode::Publication::stats` returns a cumulative `encode::Stats` snapshot of buffers read, packets and bytes written, input samples lost before encoding, and the newest packet's timestamp and wall write time (`encode::PacketWrite`).
- `encode::Codec::Aac` encodes through the platform's AAC-LC encoder. On macOS and iOS, AudioToolbox encodes mono, stereo, 3.0, 4.0, 5.0, 5.1, and 7.1, refuses 6.1, and rounds a requested bitrate to one it encodes, which `Encoder::bitrate` and the catalog report. On Windows, Media Foundation encodes mono, stereo, or 5.1; a sample rate, layout, or bitrate outside its table is refused at construction, naming what it offers, and an unset bitrate takes the lowest offered at or above 64 kbps per channel. Other hosts refuse AAC. The AudioSpecificConfig cannot declare the encoder's priming (2112 samples on AudioToolbox, none on Media Foundation), so `encode::Producer` stamps each packet that much earlier, and a caller of `encode::Encoder` publishing packets itself does the same. Where that priming would start before zero or before the previous timeline's end, the whole timeline starts up to the delay later, rather than stacking priming packets on one timestamp.
- `encode::Encoder::flush` on AAC through AudioToolbox drops the last 2112 samples of input and primes again from the next frame, so a `finish` right after it pads nothing.
- The AudioToolbox decoder reads AAC channelConfiguration 7 as 7.1 with fronts, sides, and backs, as FFmpeg does.
- PCM `encode::Config::frame_duration` must be at least a microsecond, the unit packets are stamped in.
- `capture::Source::System`, `capture::Source::App`, and `capture::apps` work on Linux with the `pipewire` feature. System audio records the default output's monitor, following the user to another output; unlike macOS and Windows it includes this process. An application is named by its Flatpak app id or its executable's path. Every running copy of it is one application (unlike Windows, which refuses a second copy): each playback stream they and the processes they started open is mixed in as they come and go, and capture ends when the last copy exits. All Wine and Proton programs share one id, the preloader's path. The `pipewire` feature now also links the `pipewire` crate, which cpal's PipeWire host already did.
- `encode::Producer::discontinuity` publishes the samples it holds before marking the break, as `finish` does, rather than dropping them, so a clip that ends while its source stays live keeps its last partial frame and the codec's lookahead. The next frame anchors after the flushed audio.
- `playout::Playout` plays a decoded track on a shared `moq_mux::sync` clock, as `moq play` does, into a `bus::Bus` through `playout::Mix`, a `playback::Engine` (with `playback`), or any `playout::Output`, steered by a `playout::Control` and read through a `playout::Observer`.
- `playback::Engine` no longer rebuilds its output after a burst of errors cpal can't classify while the stream keeps playing; it rebuilds only a stream that completes no callback for 500 ms after one. ALSA over PulseAudio reports thousands of transient `EIO`s at onset and after an underrun, which restarted the output, sometimes repeatedly, and delayed the first audio or a switch.
- A playback sink that joins its clock by skipping through its startup silence no longer snaps again on the next device callback, which clicked about 10 ms after onset or a switch.
- `Bus::tap` reads one source's own samples as `bus::Block`s stamped on the bus clock, as they enter the bus before the strip's sync delay, pan, gain, and mute, so a caller can time an event in that source (such as a clap, to calibrate `Strip::set_delay`). A tap that falls behind skips as a mix's `Reader` does; a source with no tap costs nothing extra.
- `encode::Publication::set_muted` mutes a capture publication without ending
  its track. The track declares an end, as a voice encode's pause does, so
  players stay subscribed and fill the pause with comfort noise. A buffer is
  skipped, neither encoded nor retained, when its first sample's capture
  instant falls in the mute, even when the capture hands it over after the
  unmute; one that straddles the unmute is skipped whole. That instant is an
  estimate that can run late (by a callback's delivery delay on cpal, and by
  the whole delivery delay for a buffer without a usable host capture time),
  so the first buffer published after an unmute can open with up to that much
  audio from before it. `Publication::level` keeps measuring the input while
  muted.
- Capture audio without a usable host capture time (macOS system audio, a cpal
  callback whose timestamp can't be placed, a WASAPI timestamp error) is
  placed to end when the source receives it, rather than stamped when the
  encode reads it. WASAPI packets that queued while the capture thread was
  late are placed one behind another. A cpal callback whose host capture mark
  falls nearer the callback than the buffer is long is likewise placed to end
  no later than its arrival.
- A microphone buffer with echo cancellation on is stamped at the capture
  instant of the audio it carries, rather than up to 10 ms late: the canceller
  hands back a partial frame it held from the previous callback.
- `encode::Producer::discontinuity` bounds the open group where its last packet
  ends before the marker, as a voice encode's pause does.
- `encode::Options::clock` takes an `encode::Clock`: `Host` gives an
  application running its own capture loop the same drift correction as
  `publish_capture`, with `Producer::new` or `Producer::requested` and each
  buffer stamped with its capture time on the host clock, and needs no
  `capture` feature. `Samples`, the default, advances by the sample count.

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.3...moq-audio-v0.22.4) - 2026-12-13

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.2...moq-audio-v0.22.3) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.1...moq-audio-v0.22.2) - 2026-12-08

### Other

- updated the following local packages: moq-net, hang, kio, moq-mux

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-audio-v0.22.0...moq-audio-v0.22.1) - 2026-12-07

### Other

- updated the following local packages: moq-mux

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.24...moq-audio-v0.22.0) - 2026-12-06

- `decode::Consumer::from_binding` subscribes to a rendition through a `moq_mux::Binding`, which follows a cold on-demand claim onto the job it started.
- `aec::Processor::reset` restores the state `new` built: it no longer hands the echo canceller a zero delay hint when no delay was ever set.
- [**breaking**] `Layout::Discrete` holds a `NonZeroU32`, so a zero-channel layout can't be built.
- [**breaking**] `Frame::new` takes `(timestamp, data)`, in field order.
- [**breaking**] `decode::Read::Gap::duration` is a `std::time::Duration`.
- `decode::Consumer::set_max_delay` leaves a history subscription (`Start::Oldest` with no `Delay::max`) unchanged, as `moq_video` does: it reads every group in order, so there is no budget to skip at.
- `decode::Consumer` conceals lost SILK and hybrid Opus packets (speech, the
  `Voice` encoder kind, low bitrates) as it already did CELT ones, instead of
  reading the loss as a `Read::Gap`. Opus now encodes and decodes through
  `kodecs-opus`, a safe-Rust port of libopus 1.6.1, replacing `unsafe-libopus`
  0.2.0, whose SILK concealment saturated to full scale. The same fix stops every SILK or hybrid DTX packet,
  such as one forwarded from WebRTC with DTX on, from decoding to full-scale
  noise.
- `encode::publish_capture` keeps captured audio on the host clock its video is
  stamped on: it resamples by up to 2000 ppm to follow each buffer's capture
  time, where the PTS used to advance by the device's sample count and drift by
  its clock error (0.36 s an hour at 100 ppm). A capture at the codec's rate
  slips a crossfaded frame now and then rather than filtering every sample.
  Stamps that stay over 100 ms behind for a second, such as a suspended host,
  re-anchor so the gap lands in the PTS; over 100 ms ahead, input is dropped
  until they catch up.
- A microphone stream error capture survives, such as an overrun, marks a gap
  on the next buffer, so an encode re-anchors rather than closing over the audio
  it lost and shifting everything after it earlier.
- [**breaking**] `Bus::channel` and `bus::Channel` are renamed `Bus::live` and
  `bus::Live`, pairing with `Bus::positioned` and `bus::Positioned`. See
  `MIGRATE.md`.
- `Bus::positioned` adds a bus source whose every write names the bus position
  its first frame plays at, for audio scheduled against video on the bus's
  clock. A write that would land where the bus already mixed, overlap the
  channel's own audio, or end past `bus::REACH` (200 ms) fails whole instead of
  moving. It takes the bus's sample rate. Given a nonzero stretch bound, at
  most `bus::MAX_STRETCH` (2 s), it instead plays each write after the audio
  it holds and time-stretches onto the positions, as the playback sink does
  onto its clock, so a playout target's step glides rather than writing
  silence or failing.
- A bus `Strip` has a pan, `set_pan` and `pan`, that places its source between
  left and right in every mix: constant power for a mono source, at -3 dB per
  side when centered (so a mono source now plays 3 dB quieter by default), and
  balance for any other. Only a stereo bus pans: another refuses a strip panned
  off center, and the strip refuses a pan while a channel is open on one.
- [**breaking**] the bus routes sources into several mixes. `Bus::new` returns
  the bus and the one `Driver` that advances it on the caller's clock; each mix
  has its own meter and independent readers whose blocks carry their clock
  position, and a mix-minus drops any set of its sources. A strip carries a
  per-source sync delay. See `MIGRATE.md`.
- [**breaking**] open one `capture::Producer` and pass its independent consumers
  to the bus and encoder. Samples, timestamps, source gaps, and terminal failures
  are shared; slow readers lose only their own expired buffers. See `MIGRATE.md`.
- Retained (on-demand) audio stays on the track after `encode::Control::stop`: a
  subscriber still encodes it on demand, and it expires on the track's `max_age`.
  On source failure, the driver drops the unfinished track, discards retained
  audio, and returns the error.
- The `pulseaudio` feature compiles on every platform and does nothing off
  Linux and the BSDs, so a dependent can enable the sound-server features
  unconditionally.

## [0.1.24](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.23...moq-audio-v0.1.24) - 2026-11-23

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.23](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.22...moq-audio-v0.1.23) - 2026-11-11

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.22](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.21...moq-audio-v0.1.22) - 2026-11-08

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.21](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.20...moq-audio-v0.1.21) - 2026-11-05

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.20](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.19...moq-audio-v0.1.20) - 2026-11-03

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.19](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.18...moq-audio-v0.1.19) - 2026-11-03

### Other

- updated the following local packages: kio, moq-net, moq-mux, hang

## [0.1.18](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.17...moq-audio-v0.1.18) - 2026-10-30

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.1.17](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.16...moq-audio-v0.1.17) - 2026-10-28

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.16](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.15...moq-audio-v0.1.16) - 2026-10-22

### Other

- updated the following local packages: kio, moq-net, moq-mux, hang

## [0.1.15](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.14...moq-audio-v0.1.15) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.14](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.13...moq-audio-v0.1.14) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.13](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.12...moq-audio-v0.1.13) - 2026-10-14

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.12](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.11...moq-audio-v0.1.12) - 2026-10-13

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.11](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.10...moq-audio-v0.1.11) - 2026-10-11

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.10](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.9...moq-audio-v0.1.10) - 2026-10-05

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.9](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.8...moq-audio-v0.1.9) - 2026-10-03

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.8](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.7...moq-audio-v0.1.8) - 2026-09-30

### Fixed

- *(audio)* conceal one Opus packet's length for a lost packet, not 120 ms ([#4442](https://github.com/moq-dev/moq/pull/4442))

### Other

- compile the Windows, macOS, and OBS plugin code on every PR ([#4370](https://github.com/moq-dev/moq/pull/4370))

## [0.1.7](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.6...moq-audio-v0.1.7) - 2026-09-27

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.6](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.5...moq-audio-v0.1.6) - 2026-09-26

### Other

- updated the following local packages: kio, moq-net, hang, moq-mux

## [0.1.5](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.4...moq-audio-v0.1.5) - 2026-09-26

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.4](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.3...moq-audio-v0.1.4) - 2026-09-25

### Fixed

- *(audio)* honor and validate Opus stream descriptions ([#4130](https://github.com/moq-dev/moq/pull/4130))

### Other

- *(capture)* drive native capture through clock edge cases in CI ([#4125](https://github.com/moq-dev/moq/pull/4125))

## [0.1.3](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.2...moq-audio-v0.1.3) - 2026-09-25

### Added

- *(mux)* measure encoder flush jitter per rendition ([#3940](https://github.com/moq-dev/moq/pull/3940))

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.1...moq-audio-v0.1.2) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-audio-v0.1.0...moq-audio-v0.1.1) - 2026-09-24

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.0.27](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.26...moq-audio-v0.0.27) - 2026-09-23

### Other

- updated the following local packages: hang, moq-mux

## [0.0.26](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.25...moq-audio-v0.0.26) - 2026-09-23

### Added

- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- [**breaking**] borrow publisher finish so abort can still run ([#3714](https://github.com/moq-dev/moq/pull/3714))
- *(hang)* [**breaking**] timelines only move forward ([#3711](https://github.com/moq-dev/moq/pull/3711))

### Fixed

- *(audio)* [**breaking**] enforce exclusive AEC ownership ([#3844](https://github.com/moq-dev/moq/pull/3844))
- *(moq-audio,moq-video)* build capture and Android again, and gate both on PRs ([#3850](https://github.com/moq-dev/moq/pull/3850))
- *(ci)* repair nightly and meta-review failures ([#3799](https://github.com/moq-dev/moq/pull/3799))
- *(net)* drop origin source track when last reader leaves

### Other

- *(rs)* read constant-size chunks with as_chunks ([#3899](https://github.com/moq-dev/moq/pull/3899))
- *(quest)* complete the media release review ([#3878](https://github.com/moq-dev/moq/pull/3878))
- Report dropped playback sample frames ([#3845](https://github.com/moq-dev/moq/pull/3845))
- *(audio)* [**breaking**] separate configuration contracts ([#3843](https://github.com/moq-dev/moq/pull/3843))
- *(audio)* [**breaking**] expose demand without track authority ([#3842](https://github.com/moq-dev/moq/pull/3842))
- Unify mux track and rendition ownership ([#3857](https://github.com/moq-dev/moq/pull/3857))
- Make media backends optional ([#3839](https://github.com/moq-dev/moq/pull/3839))
- *(audio)* [**breaking**] remove ineffective FEC flag ([#3841](https://github.com/moq-dev/moq/pull/3841))
- Merge origin/main into dev
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914

### Changed

- PipeWire and PulseAudio host flags no longer activate device I/O without
  `capture` or `playback`.
- [**breaking**] separate source PCM, codec settings, decoded output, and subscription policy;
  replace ambiguous channel counts with `Layout` and add explicit decoder backend selection.
- [**breaking**] `encode::Producer::finish` borrows (`&mut self`) instead of consuming, so a later
  `abort(self)` can still run after a clean end. Writes after finish fail with `Closed`.
- [**breaking**] `encode::Producer::track` is replaced by the watch-only `demand()`,
  `publish_capture` takes `PublicationOptions`, `Resampler` is no longer exported, and
  `Frame` and `encode::Encoded` are non-exhaustive with `new` constructors.
- [**breaking**] The `fec` flag is removed from `encode::Settings` and `Options`; it never
  produced redundancy.
- [**breaking**] `aec::Canceller` is `aec::Control`, `playback::Engine::canceller` returns
  `Result`, and `capture::Config::aec` takes a `Control`. An engine owns one AEC reference and a
  control attaches to one live microphone; conflicts fail with `Error::Busy`.
- [**breaking**] `playback::Sink::write` returns `playback::Write`, reporting accepted and
  dropped input sample frames instead of silently discarding overflow.

## [0.0.25](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.24...moq-audio-v0.0.25) - 2026-09-17

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.0.24](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.23...moq-audio-v0.0.24) - 2026-09-13

### Fixed

- *(moq-video,moq-audio)* open a decoder at the live edge ([#3565](https://github.com/moq-dev/moq/pull/3565))

## [0.0.23](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.22...moq-audio-v0.0.23) - 2026-09-09

### Added

- *(moq-audio)* [**breaking**] let publish_capture carry a catalog extension ([#3356](https://github.com/moq-dev/moq/pull/3356))
- *(audio,video)* compile the device, render, and VAAPI code by default ([#3353](https://github.com/moq-dev/moq/pull/3353))

### Fixed

- *(audio)* stamp resampled output from the frames it starts with ([#3482](https://github.com/moq-dev/moq/pull/3482))
- *(moq-audio)* treat a media gap as a hole rather than a splice ([#3386](https://github.com/moq-dev/moq/pull/3386))

### Other

- *(deps)* bump the cargo group with 2 updates ([#3476](https://github.com/moq-dev/moq/pull/3476))
- take every feature that needs a library or libclang at build time off the defaults ([#3464](https://github.com/moq-dev/moq/pull/3464))
- *(moq-audio)* scope the local-task guidance to macOS ([#3436](https://github.com/moq-dev/moq/pull/3436))
- *(moq-audio,moq-cli)* assert publish_capture stays Send off macOS ([#3433](https://github.com/moq-dev/moq/pull/3433))
- *(deps)* bump the cargo group across 1 directory with 5 updates ([#3395](https://github.com/moq-dev/moq/pull/3395))

## [0.0.22](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.21...moq-audio-v0.0.22) - 2026-09-02

### Added

- *(moq-audio)* [**breaking**] reach devices through PipeWire or PulseAudio ([#3328](https://github.com/moq-dev/moq/pull/3328))
- *(moq-audio)* expose Opus DTX classification ([#3238](https://github.com/moq-dev/moq/pull/3238))
- *(moq-audio)* control microphone publication ([#3235](https://github.com/moq-dev/moq/pull/3235))

### Fixed

- *(moq-audio)* let a capture publication outlive a missing input ([#3337](https://github.com/moq-dev/moq/pull/3337))
- *(moq-audio)* negotiate a stereo output before a mono one ([#3327](https://github.com/moq-dev/moq/pull/3327))

### Added

- [**breaking**] *(moq-audio)* report Opus discontinuous transmission as an `Activity` on the audio itself: `Frame` gains an `activity` field (build one with the new `Frame::new`), `Encoder::encode` returns `encode::Encoded`, `Decoder::decode` returns `decode::Decoded`, and `encode::Producer::activity` reports what was published most recently ([#2481](https://github.com/moq-dev/moq/issues/2481))
- [**breaking**] *(moq-audio)* reject an Opus bitrate too low for the frame duration to code any audio, which libopus otherwise accepts and answers with empty frames

## [0.0.21](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.20...moq-audio-v0.0.21) - 2026-09-01

### Fixed

- *(moq-audio)* keep capture callbacks realtime-safe ([#3245](https://github.com/moq-dev/moq/pull/3245))
- *(moq-audio)* bound playback driver commands ([#3170](https://github.com/moq-dev/moq/pull/3170))
- *(audio)* recover microphone capture after device errors ([#3179](https://github.com/moq-dev/moq/pull/3179))

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.0.20](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.19...moq-audio-v0.0.20) - 2026-08-26

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.0.19](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.18...moq-audio-v0.0.19) - 2026-08-24

### Added

- *(audio)* decode AAC-LC ([#2968](https://github.com/moq-dev/moq/pull/2968))

### Fixed

- *(audio)* drain Opus lookahead on finish ([#3008](https://github.com/moq-dev/moq/pull/3008))
- *(audio)* make the resampler tell the truth about where its samples belong ([#2992](https://github.com/moq-dev/moq/pull/2992))

## [0.0.18](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.17...moq-audio-v0.0.18) - 2026-08-20

### Other

- updated the following local packages: moq-mux

## [0.0.17](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.16...moq-audio-v0.0.17) - 2026-08-07

### Added

- *(cli)* add moq play ([#2697](https://github.com/moq-dev/moq/pull/2697))

## [0.0.16](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.15...moq-audio-v0.0.16) - 2026-08-06

### Added

- *(hang)* declare a configurable 30s retention on media tracks, and fix relayed cache misses ([#2615](https://github.com/moq-dev/moq/pull/2615))
- fail-fast retries: jittered backoff bounded by time, not error type ([#2647](https://github.com/moq-dev/moq/pull/2647))

## [0.0.15](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.14...moq-audio-v0.0.15) - 2026-07-29

### Added

- *(moq-audio)* cancel the speaker's echo out of the microphone ([#2538](https://github.com/moq-dev/moq/pull/2538))

## [0.0.14](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.13...moq-audio-v0.0.14) - 2026-07-27

### Added

- *(moq-audio)* play decoded PCM out a speaker ([#2529](https://github.com/moq-dev/moq/pull/2529))

## [0.0.13](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.12...moq-audio-v0.0.13) - 2026-07-25

### Added

- *(moq-mux)* caller-driven audio grouping via dumb importers ([#2496](https://github.com/moq-dev/moq/pull/2496))
- *(moq-audio)* add PCM codec ([#2493](https://github.com/moq-dev/moq/pull/2493))

### Fixed

- *(moq-audio)* bound capture buffer queue ([#2487](https://github.com/moq-dev/moq/pull/2487))
- *(opus)* propagate pre-skip and encoder controls ([#2492](https://github.com/moq-dev/moq/pull/2492))

## [0.0.12](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.11...moq-audio-v0.0.12) - 2026-07-24

### Added

- *(moq-mux,moq-boy)* mark discontinuities, and never time a sample across one ([#2475](https://github.com/moq-dev/moq/pull/2475))

## [0.0.11](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.10...moq-audio-v0.0.11) - 2026-07-23

### Other

- *(rust)* pin the toolchain and correct the MSRV claims ([#2462](https://github.com/moq-dev/moq/pull/2462))

## [0.0.10](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.9...moq-audio-v0.0.10) - 2026-07-22

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- *(mux)* [**breaking**] unseal catalog renditions and make timelines explicit/shareable ([#2420](https://github.com/moq-dev/moq/pull/2420))
- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- Merge remote-tracking branch 'origin/main' into dev
- *(deps)* bump the cargo group with 2 updates ([#2409](https://github.com/moq-dev/moq/pull/2409))

## [0.0.9](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.8...moq-audio-v0.0.9) - 2026-07-16

### Added

- *(moq-mux)* cut(end) as the group boundary ([#2270](https://github.com/moq-dev/moq/pull/2270))

## [0.0.8](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.7...moq-audio-v0.0.8) - 2026-07-09

### Other

- Per-track timeline index for each media track ([#2109](https://github.com/moq-dev/moq/pull/2109))

## [0.0.7](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.6...moq-audio-v0.0.7) - 2026-07-04

### Other

- [codex] Future-proof moq-net metadata structs ([#2046](https://github.com/moq-dev/moq/pull/2046))

## [0.0.6](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.5...moq-audio-v0.0.6) - 2026-06-30

### Other

- API cleanup before the semver bump ([#1941](https://github.com/moq-dev/moq/pull/1941))
- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))

## [0.0.5](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.4...moq-audio-v0.0.5) - 2026-06-23

### Other

- updated the following local packages: moq-mux

## [0.0.4](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.3...moq-audio-v0.0.4) - 2026-06-16

### Fixed

- *(moq-audio)* surface denied/unavailable mic instead of hanging ([#1708](https://github.com/moq-dev/moq/pull/1708))

## [0.0.3](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.2...moq-audio-v0.0.3) - 2026-06-10

### Added

- *(moq-video,moq-cli)* webcam capture and publish ([#1669](https://github.com/moq-dev/moq/pull/1669))
- *(hang,json,moq-mux)* generic catalog with application extensions ([#1658](https://github.com/moq-dev/moq/pull/1658))

### Added

- `capture` feature: `capture::Microphone` captures an input device via cpal
  (pure-Rust: CoreAudio / WASAPI / ALSA) yielding PCM frames, and
  `capture::publish_microphone` runs the mic -> Opus -> publish loop on demand
  (the catalog is registered up front from the device format, but the mic only
  opens while a subscriber is listening). Off by default so audio-only consumers
  don't pull cpal / ALSA. Encoding stays on unsafe-libopus.
- `AudioProducer` timestamps are now anchored to the first frame's wall clock,
  with `reset_epoch()` to re-anchor after an idle gap (so a released-and-reopened
  microphone stays aligned with a wall-clock video track rather than compressing
  the gap out). Mirrors moq-boy.

## [0.0.2](https://github.com/moq-dev/moq/compare/moq-audio-v0.0.1...moq-audio-v0.0.2) - 2026-06-03

### Other

- *(deps)* bump the cargo group (with code fixes for rand/rubato/rcgen) ([#1603](https://github.com/moq-dev/moq/pull/1603))

## [0.0.1](https://github.com/moq-dev/moq/releases/tag/moq-audio-v0.0.1) - 2026-05-24

### Added

- add moq-audio crate, raw-audio FFI, and rename moq-codec to moq-video ([#1484](https://github.com/moq-dev/moq/pull/1484))
