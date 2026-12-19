---
title: moq-audio
description: Native audio capture, filters, codecs, playback, and echo cancellation
---

# moq-audio

[![crates.io](https://img.shields.io/crates/v/moq-audio)](https://crates.io/crates/moq-audio)
[![docs.rs](https://docs.rs/moq-audio/badge.svg)](https://docs.rs/moq-audio)

The audio half of a native call: microphone in, hang track out, speaker at
the far end. `moq import capture` and `moq play` use it. There is no C
toolchain or codec package to install, apart from ALSA headers on Linux when
capture or playback is enabled.

| Module | Does |
| --- | --- |
| `capture` | Microphones via CoreAudio, WASAPI, ALSA (and PipeWire/PulseAudio hosts), plus system audio on macOS and Windows and one application's audio on Windows; with `pipewire`, system and application audio on Linux too |
| `encode` | PCM to Opus (mono or stereo, tuned for voice or music) or raw PCM. On macOS and iOS, AudioToolbox adds AAC-LC in mono, stereo, 3.0, 4.0, 5.0, 5.1, or 7.1. On Windows, Media Foundation adds AAC-LC in mono, stereo, or 5.1, at the rates and bitrates its encoder offers (Windows N needs the Media Feature Pack) |
| `decode` | Opus (up to 7.1), PCM, AAC-LC (mono or stereo), and AC-3 and E-AC-3 (up to 5.1) back to PCM, resampled to the rate you want. On macOS and iOS, AudioToolbox adds HE-AAC v1 and v2, multichannel AAC, MP3, and FLAC. On Windows, Media Foundation adds HE-AAC v1 and v2 that the AudioSpecificConfig signals and multichannel AAC-LC (Windows N needs the Media Feature Pack for these; mono and stereo AAC-LC always decodes in software there) |
| `playback` | One output device mixing every track in a call, with click-free volume ramps, each track's received audio stretched onto the caller's clock (`Sink::due`) |
| `playout` | Plays a decoded track on a shared presentation clock beside its video, as `moq play` does: the [jitter rules](/concept/audio-jitter) a native player follows, into a bus or (with `playback`) a device |
| `filter` | Per-source chains of noise suppression (WebRTC's, then RNNoise), noise gate, compressor, lookahead limiter, ducking, and third-party CLAP and VST3 plugins |
| `aec` | Acoustic echo cancellation (a port of WebRTC's) for caller-supplied PCM or the built-in devices |
| `bus` | Routes sources into several mixes, each with its own meter and mix-minus, advanced on the caller's clock |

Open one `capture::Producer`, give a consumer to each bus channel or encoder,
and run the producer alongside them. They share samples and capture timestamps;
a slow reader loses only its own expired audio. Dropping the producer releases
the device, and a device failure ends every reader with the same error.

A device opens at a format a bus or encoder can remix: its default when that
is mono or stereo, else its mono or stereo format at another rate, else its
first two inputs as stereo. `capture::Config::inputs` picks other inputs, such
as `capture::Inputs::stereo(2, 3)` for the inputs an audio interface labels 3
and 4: channels count from zero, so a UI adds 1. One input delivers mono, two
stereo, and more discrete channels, and echo cancellation sees only the
delivered inputs. To keep all n channels, set `capture::Config::channels` to
n and encode with `Layout::Discrete(n)`. The bindings and JS don't expose capture configuration; when
they do, inputs map to the same non-empty list of zero-based channels.

A capture's `filter::Chain` runs before its readers split off, so the bus and
the source's own track both carry the filtered sound; gain and mute stay in the
bus strip. Change the chain while capture runs: a filter that keeps its place
keeps its state, so dragging a threshold resets nothing. Ducking turns music
down while another chain's output (the microphone's) is active. Each plugin
runs in its own `moq-audio-plugin-host` process (the `plugin-host` feature), and
the capture never waits on it: a block the plugin answers late passes through
unfiltered, and a plugin that crashes, hangs, or keeps missing is bypassed and
reported as failed. `Chain::editor` opens a plugin's own editor window in that
host process, so a crashing editor costs only its plugin, and `Chain::state`
asks that host for the plugin's settings, every edit included, as an opaque
blob to keep in a scene file; a `filter::Plugin` whose `initial_state` carries
the blob starts with it. Editors use Cocoa on macOS,
Win32 on Windows, and X11 on Linux. Noise suppression and the limiter delay the source by 20 ms
and 5 ms, and a plugin by at least 20 ms plus the delay it reports for its own
processing; the capture timestamps account for it.

The bus owns no clock: whoever owns the audio clock, such as a program
clock on `kio::clock` or a device callback, advances its one driver by the
frames that clock moved, so tests step it on virtual time. Each mix sums only
the sources routed into it, and its readers get blocks stamped with their
position on that clock, so a reader that falls behind skips its own audio
without stalling the mix. A positioned channel takes audio already scheduled
on that clock, such as decoded media timed against its video; given a stretch
bound, it glides onto positions that move with a playout target, as playback
glides onto its clock, instead of writing silence or failing at each step.
A tap reads one source's own samples, stamped on the same clock, as they
enter the bus before its sync delay, pan, gain, and mute, so a caller can time an
event in that source (a clap, for a sync calibration) against the clock.

A capture encodes on demand by default (`encode::Capture::on_demand`; set it `false` to
encode for the whole publish): without a subscriber (a track info query or a fetch alone does not count), the encoder keeps raw PCM
up to the track's `max_age`, then encodes the part of that history within the
subscribers want, from a live join's lag (its playout delay plus the codec's warmup)
bounded by its max delay, before continuing live when someone subscribes. A join with
no lag limit, as every join before moq-lite-07 is, gets the retained audio within its max delay. With an unlimited `max_age` it keeps at most 30 seconds
(about 11.5 MB for 48 kHz stereo f32). Dropping an encoder leaves the shared capture running. A device
failure drops the track at once, discarding the retained history, and the encoder returns the error. Opus packs 20 ms per packet by default,
or 10 ms with a shorter `frame_duration`. Groups carry at least 100 ms by default,
so a relay keeps one stream per 100 ms rather than one per packet. `encode::Options::join`
changes that minimum; a join shorter than a packet puts every packet in its own
group, and zero is refused. Longer groups
mean fewer streams per relay but coarser loss. An encode of `Kind::Voice`, as
`moq import capture` makes of a microphone, sends nothing while its talker is
silent: libopus decides when speech stops, the track declares the end as a
push-to-talk mute does, and players fill the pause with comfort noise.
`encode::Publication::set_muted` declares that end on any capture encode: subscribers stay
subscribed, the level keeps measuring the input, and the unmuted audio resumes at its capture
instant. A buffer is judged by the capture instant of its first sample, so one that straddles the
unmute is skipped whole, and that instant is only as accurate as the source's estimate of it
(below). AAC-LC encodes only
through a platform encoder (AudioToolbox on macOS and iOS, Media Foundation on Windows), so
other hosts, and Windows N without the Media Feature Pack, refuse an AAC encode request. The
AudioSpecificConfig cannot declare the encoder's priming, 2112 samples on AudioToolbox and none on
Media Foundation, so `encode::Producer` stamps each packet that much earlier; a caller publishing
`encode::Encoder` packets itself does the same, and `Encoder::flush` on AudioToolbox drops the
last 2112 samples of input, where `finish` drains them. 6.1 has
no AAC channel configuration and is refused. AAC's 7.1 configuration names a center, three
channel pairs, and an LFE, and decoders disagree on the pairs: moq-audio fills them as fronts,
sides, and backs, the way FFmpeg (browsers, OBS) reads them, so a player that honors
AudioToolbox's labels (Safari, macOS players) plays the front pair from front-of-center speakers
and the sides and backs one pair forward.

A `decode::Consumer` drops a packet its codec rejects (truncated, corrupt, or using a
feature the codec lacks) and reads on, so one bad packet costs only its own media:
it warns once per run of rejected packets and counts them in `Stats::errors`. Every
error `read` returns ends the track.

A `playout::Playout` places a `decode::Consumer`'s audio where a
`moq_mux::sync::Producer` says it is due, so audio and video share one clock. It
holds the track's jitter target on that clock, fills short holes with silence and
skips long ones, plays a declared silence as comfort noise until the next utterance
is due, and resumes a replacement track where the one it replaces ended. It writes
through `playout::Mix` to a bus a program clock advances, or to a
`playback::Engine`, or to any `playout::Output`. A `playout::Control` sets its
catalog delay and retires it, and a `playout::Observer` reads where it is
sounding, its running counters, and each utterance after a declared silence.

Playback writes never block: samples that do not fit are dropped and
reported, and retrying them would only add latency. Voice activity is read off the Opus
stream, so a call UI needs no second detector. Echo cancellation pairs one
playback engine with one live microphone, or processes playback and microphone
PCM supplied by another audio stack. A microphone buffer is stamped at
the capture instant of its first sample, so it lines up with video acquired
then, echo cancellation included: the canceller hands back up to 10 ms it held from the
previous callback, and the stamp moves back by as much. The instant is an estimate. cpal's
timestamps are placed on the monotonic clock by the earliest arrival the stream predicts, which
still runs late by the shortest delay a callback was delivered with. A source with no usable
capture time (macOS system audio, a cpal callback whose timestamp can't be placed, a WASAPI
timestamp error) places the buffer to end when it received it, which runs late by its whole
delivery delay. Either estimate running late lets the first buffer after an unmute open with up
to that much audio captured just before it.

```bash
cargo add moq-audio --features playback
cargo add moq-audio --features capture,playback  # Built-in devices; Linux: cpal links libasound
cargo add moq-audio                               # PCM echo processing needs no device feature
cargo add moq-audio --features capture,pipewire
cargo add moq-audio --features plugin-host        # Plugins: also ship a host program, below
```

Cargo never builds a dependency's programs, so an app loading plugins ships
their host one of two ways. Install `moq-audio-plugin-host` at the same
version as the app's `moq-audio` (their pipe protocol is not versioned) and
place it beside the app's executable, where `filter::plugin::Host::default()` looks:

```bash
cargo install moq-audio --version "=$MOQ_AUDIO_VERSION" --features plugin-host --bin moq-audio-plugin-host --root dist
```

Or ship one executable: point `filter::plugin::Host::new(std::env::current_exe()?)`
with an argument such as `--plugin-host` at the app itself, and have its `main`
call `filter::plugin::serve()` first thing when it sees that argument, on the
main thread, which a plugin's editor window needs.

`pipewire` and `pulseaudio` only take effect on Linux and the BSDs; elsewhere they compile to nothing, so a dependent can enable them on every platform. There, `pulseaudio` changes nothing without `capture` or `playback`. On Linux, `pipewire` always links libpipewire-0.3, since Cargo cannot make a dependency need two features.

API: [docs.rs/moq-audio](https://docs.rs/moq-audio). Pair with
[`moq-video`](/lib/rs/moq-video). `moq play` and `<moq-watch>` use the same
[audio jitter](/concept/audio-jitter) target. The browser also reuses a sibling track’s estimate on the same path
and slows video during small delay rises. Native `moq_mux::sync` and
`moq_audio::playout` do not yet apply those two rules.
