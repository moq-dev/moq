# [L] moq-audio's Linux audio leaves cpal for hosts loaded at runtime

## Goal

On Linux, moq-audio's capture, playback, and device listing run on three
hosts it drives itself, each loaded at runtime and skipped when its library
is missing: PipeWire through `kodecs-pipewire`, PulseAudio through the
pure-Rust `pulseaudio` crate (a protocol client, no library), and ALSA
through `kodecs-alsa`. A Linux build then needs no system headers,
pkg-config, or libclang, carries no load-time requirement on libasound or
libpipewire, and still finds devices on a host with no sound server. macOS
and Windows stay on `cpal` (CoreAudio, WASAPI), which leaves the Linux
dependency graph.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[moq-dev/kodecs#36](https://github.com/moq-dev/kodecs/pull/36)'s
follow-up): ✅ Linux audio moves off upstream `cpal` onto `kodecs-pipewire`,
pure-Rust `pulseaudio`, and `kodecs-alsa`, waiting on kodecs's publishes
(rejected: replanning only once both publish; keeping the wait on
[RustAudio/cpal#1421](https://github.com/RustAudio/cpal/issues/1421)). This
replaces the 2026-10-08 plan to park until cpal loads libasound at runtime
and the 2026-11-15 one to fork cpal, alsa, and alsa-sys once that wait
blocked: #1421 got no decision (a cpal maintainer replied that an optional
ALSA host would break existing builds), and kodecs now plans both crates,
loaded with `dlopen` and built from checked-in bindings (rejected there: a
cpal fork; a cross-platform `kodecs-audio` wrapper).

Guidance:

- A Linux host layer behind moq-audio's existing `capture` and `playback`
  API, with `cpal` a dependency for macOS and Windows only. Cover what
  moq-audio takes from cpal today (devices, the default device, input and
  output streams with a period, sample formats), not a general audio API.
- Host order: PipeWire, PulseAudio, then ALSA, so a machine running a sound
  server keeps its routing and device names and a headless one still reaches
  ALSA. Both kodecs crates expose `load() -> Result<(), LoadError>` with an
  injectable loader, as `kodecs-nvenc` does: call it at setup, fall through
  on a `LoadError` or when a sound server refuses the connection (PulseAudio
  has no `load()`, and a loaded libpipewire on a headless host has no server),
  and fail loudly only when no host connects.
- PulseAudio periods: ask for about 20 ms in both directions, since the
  server's default is 2 s
  ([PulseAudio capture periods](/quest/m3/pulseaudio-capture-period.md));
  carry that quest's rule over if it landed on cpal's host first.
- moq-audio's `pipewire` and `pulseaudio` features only customize cpal
  today. With every host loaded at runtime they may have nothing left to
  pick; decide in the PR whether they stay as host opt-outs or go (removing
  a feature breaks moq-audio's dependents), with moq-cli's matching flags.
- Tests: each host for real in `just rs audio-devices` (the private null
  sink serves PulseAudio; kodecs tests ALSA's `null` PCM and a private
  headless PipeWire daemon the same way), a missing-library test per host,
  and `readelf -d` on a `capture,playback` build listing neither
  `libasound.so.2` nor `libpipewire-0.3.so.0` under `NEEDED`.
- Update moq-audio's and moq-cli's feature comments that call libasound a
  build-time link.

Public API: `capture` and `playback` are unchanged; moq-audio's host
features may change (above). Wire: none.

## Waiting

- moq-dev/kodecs: `kodecs-alsa` and `kodecs-pipewire` are published on
  crates.io. Check with `cargo info kodecs-alsa` and
  `cargo info kodecs-pipewire`.

## Related

- [Ship capture and playback](/quest/m3/cli-packaging.md) - needs the microphone path to start without system libraries
- [moq-video's PipeWire on kodecs](/quest/m3/video-pipewire-kodecs.md) - the same crate for screen and camera capture
