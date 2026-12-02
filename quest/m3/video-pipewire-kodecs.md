# [M] moq-video's PipeWire capture loads libpipewire at runtime

## Goal

moq-video's `pipewire` feature (portal screen and window capture, and
`pipewire:` cameras) depends on `kodecs-pipewire` instead of the `pipewire`
0.10 crate, so a build needs no libpipewire headers, pkg-config, or libclang,
and a binary built with it starts on a host without libpipewire, where only
PipeWire sources fail, saying why. `pipewire` then joins moq-video's default
features, and moq-cli's `full`
([Ship capture and playback](/quest/m3/cli-packaging.md)) can include it.
Non-goal: moq-audio's PipeWire host
([Linux audio off cpal](/quest/m3/cpal-alsa-runtime.md)).

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[moq-dev/kodecs#36](https://github.com/moq-dev/kodecs/pull/36)'s
follow-up): ✅ migrate moq-video's `pipewire` feature to `kodecs-pipewire` so
`pipewire` joins the defaults and moq-cli's `full`, waiting on its publish
(rejected: replanning only once it publishes; keeping `pipewire` opt-in for
its load-time libpipewire link).

- `kodecs-pipewire` is kodecs's trimmed fork of pipewire-rs 0.10, folding
  `pipewire`, `libspa`, and their sys crates into one crate that loads
  `libpipewire-0.3.so.0` with `dlopen` and replaces the `bindgen` and `cc`
  shims with pure-Rust SPA helpers. kodecs plans it as a drop-in for
  `capture/pipewire.rs`: `init()` stays infallible, and `load() ->
  Result<(), LoadError>` runs at setup. Call `load()` where a PipeWire
  source opens or lists, and fail that source with the `LoadError`, never the
  process.
- `pipewire` implies `capture` today. Make it apply only when `capture` is
  on, as moq-audio's host features do, so joining the defaults doesn't turn
  `capture` on before
  [ALSA without a load-time link](/quest/m3/capture-alsa-link.md) does.
- Update the feature comments in `rs/moq-video/Cargo.toml` and
  `rs/moq-cli/Cargo.toml`, `doc/bin/cli.md`'s "links libpipewire" note, and
  `flake.nix`'s comment on why the dev shell carries pipewire (bindgen and
  pkg-config no longer need it; tests may still load it).
- Verify: `readelf -d` on a `capture,pipewire` build lists no
  `libpipewire-0.3.so.0` under `NEEDED`; it starts, and lists V4L2 cameras,
  on a host without libpipewire; and portal screen capture and a PipeWire
  camera still work on a host with it.

Public API: none beyond the default feature set. Wire: none.

## Waiting

- moq-dev/kodecs: `kodecs-pipewire` is published on crates.io. Check with
  `cargo info kodecs-pipewire`.

## Related

- [Linux audio off cpal](/quest/m3/cpal-alsa-runtime.md) - moq-audio's PipeWire host on the same crate
