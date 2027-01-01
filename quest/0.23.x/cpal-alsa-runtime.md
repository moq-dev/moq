# [L] moq-audio's Linux audio leaves cpal for hosts loaded at runtime

## Goal

On Linux, moq-audio's capture, playback, and device listing run on two
hosts it drives itself, each loaded at runtime and skipped when its library
is missing: PipeWire through `kodecs-pipewire` and ALSA through
`kodecs-alsa`, dropping the pure-Rust PulseAudio host. A Linux build then
needs no system headers, pkg-config, or libclang, carries no load-time
requirement on libasound or libpipewire, and still finds devices on a host
with no sound server. Keep the existing `pulseaudio` Cargo feature in
`moq-audio` and `moq-cli` as a no-op until `0.23` (`version.json`
`phase = "additive"`). macOS and Windows stay on `cpal` (CoreAudio,
WASAPI), which leaves the Linux dependency graph.

## Plan

Decided 2026-12-11 (maintainer, `/quest-import` of
[moq-dev/moq#11312](https://github.com/moq-dev/moq/issues/11312)),
superseding the 2026-12-01 three-host plan: ✅ simplify Linux audio from
three hosts to two, PipeWire (`kodecs-pipewire`) then ALSA (`kodecs-alsa`),
dropping the pure-Rust `pulseaudio` host; keep the existing `pulseaudio`
Cargo feature in `moq-audio` and `moq-cli` as a no-op until `0.23`
(`version.json` `phase = "additive"`); and delete
`quest/m3/pulseaudio-capture-period.md` as moot (rejected: keeping
`pulseaudio-capture-period.md` as an interim fix; keeping the 2026-12-01
three-host plan). Accepted trade-off: PulseAudio-only systems fall back to
ALSA's `default` device through the `pulse` plugin (requires
`alsa-plugins`, offers no named device selection, has coarser latency, and
emits transient `EIO`s already tolerated by `playback::Engine` in
`rs/moq-audio/src/playback/driver.rs`).

Earlier context (2026-12-01, maintainer, `/quest-import` of
[moq-dev/kodecs#36](https://github.com/moq-dev/kodecs/pull/36)'s
follow-up): Linux audio moves off upstream `cpal` onto kodecs's
`dlopen`-loaded crates built from checked-in bindings, waiting on
kodecs's publishes rather than [RustAudio/cpal#1421](https://github.com/RustAudio/cpal/issues/1421)
or a cpal fork.

Guidance:

- A Linux host layer behind moq-audio's existing `capture` and `playback`
  API, with `cpal` a dependency for macOS and Windows only. Cover what
  moq-audio takes from cpal today (devices, the default device, input and
  output streams with a period, sample formats), not a general audio API.
  Move Linux system and per-application loopback capture
  (`rs/moq-audio/src/capture/pipewire.rs`) off the `pipewire` crate onto
  `kodecs-pipewire` as well, using its redesigned post-`0.1.0` API (including
  the `client` and `link` modules, thread-confined loop, buffer leases, and
  `roundtrip`, letting `rs/moq-audio/src/capture/pipewire.rs:812` delete its
  local `roundtrip`), so `moq-audio` drops its direct `pipewire` dependency
  and carries no load-time `libpipewire-0.3.so.0` dependency even when the
  `pipewire` feature is enabled. While rewriting `capture/pipewire.rs`, also
  incorporate the PipeWire system-capture exclusion constraints from reverted
  `#14491` (folded here 2027-01-01 from `audio-pipewire-limiter-and-bus-stats`):
  buffer `Node` and `Port` globals unconditionally and reconcile in `relink()`
  (handling recycled `pw_map` global IDs regardless of `Client -> Node -> Port`
  arrival order), defer client classification until our own recorder client ID
  is bound instead of caching `Err("unknown PipeWire recorder PID")`, and share
  one owner-classification parser between `Target::App` and recorder exclusion.
- Host order: PipeWire (`kodecs-pipewire`), then ALSA (`kodecs-alsa`), so a
  modern Linux desktop keeps PipeWire's routing and device names, a
  headless or embedded host reaches kernel ALSA directly, and a
  PulseAudio-only host falls back to ALSA's `default` device via the
  `pulse` plugin. Both kodecs crates expose `load() -> Result<(), LoadError>`
  with an injectable loader, as `kodecs-nvenc` does: call it at setup, fall
  through on a `LoadError` or when a loaded `libpipewire` has no running
  server and refuses the connection, and fail loudly only when no host
  connects.
- Remove cpal's Linux PulseAudio period special case in
  `playback::device::buffer_size` (`rs/moq-audio/src/playback/device.rs`)
  once Linux leaves `cpal`, since macOS and Windows do not use PulseAudio.
- Cargo features: keep `moq-audio`'s and `moq-cli`'s `pulseaudio` feature
  as a documented no-op while `version.json` `phase = "additive"`, filing a
  `0.23` follow-up to remove it (or removing it directly if this quest
  lands in `0.23`). Keep `moq-audio`'s `pipewire` feature additive-safe
  while `phase = "additive"` (folding runtime-loaded PipeWire into
  `capture`/`playback` and keeping `pipewire` as an alias/no-op until
  `0.23`, matching [moq-video's PipeWire on kodecs](/quest/0.23.x/video-pipewire-kodecs.md)),
  alongside `moq-cli`'s matching flags.
- Tests: exercise both hosts for real in `just rs audio-devices`
  (`rs/manual.just`: private headless PipeWire daemon via `test/lib/pipewire.py`,
  and ALSA via `null` PCM plus ALSA's `pulse` plugin against
  `test/lib/pulse.py` to cover the PulseAudio fallback), a missing-library
  test per host, and `readelf -d` on a `capture,playback` build listing
  neither `libasound.so.2` nor `libpipewire-0.3.so.0` under `NEEDED`.
- Update feature comments in `rs/moq-audio/Cargo.toml`,
  `rs/moq-cli/Cargo.toml`, and `doc/lib/rs/moq-audio.md` to drop libasound
  build-time link notes and document `pulseaudio` as a no-op until `0.23`.

Public API: `capture` and `playback` are unchanged; `pulseaudio` (and
`pipewire` while `phase = "additive"`) stay as no-op/alias Cargo features
until `0.23`. Wire: none.

## Related

- [Ship capture and playback](/quest/parked/cli-packaging.md) - needs the microphone path to start without system libraries
- [moq-video's PipeWire on kodecs](/quest/0.23.x/video-pipewire-kodecs.md) - the same crate for screen and camera capture
