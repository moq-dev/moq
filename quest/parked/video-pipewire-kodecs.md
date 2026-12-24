# [M] moq-video's PipeWire capture loads libpipewire at runtime

## Goal

moq-video's `pipewire` feature (portal screen and window capture, and
`pipewire:` cameras) depends on `kodecs-pipewire` instead of the `pipewire`
0.10 crate, so a build needs no libpipewire headers, pkg-config, or libclang,
and a binary built with it starts on a host without libpipewire, where only
PipeWire sources fail, saying why. PipeWire then folds into `capture`, so
every capture build carries it (including `moq-cli`'s default build once
[Ship capture and playback](/quest/parked/cli-packaging.md), which also waits on
Linux audio loading at runtime, turns `capture` on there), and `pipewire` stays as an alias for `capture`.
Non-goal: moq-audio's PipeWire host
([Linux audio off cpal](/quest/parked/cpal-alsa-runtime.md)).

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[moq-dev/kodecs#36](https://github.com/moq-dev/kodecs/pull/36)'s
follow-up): ✅ migrate moq-video's `pipewire` feature to `kodecs-pipewire` so
`pipewire` joins the defaults (reaching `moq-cli`'s default features through
[cli-packaging](/quest/parked/cli-packaging.md)), waiting on its publish
(rejected: replanning only once it publishes; keeping `pipewire` opt-in for
its load-time libpipewire link).

- `kodecs-pipewire` is kodecs's trimmed fork of pipewire-rs 0.10, folding
  `pipewire`, `libspa`, and their sys crates into one crate that loads
  `libpipewire-0.3.so.0` with `dlopen` and replaces the `bindgen` and `cc`
  shims with pure-Rust SPA helpers. Per
  [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449)
  (`quest/m1/kodecs-pipewire/` upstream), its API after `0.1.0` diverges from
  pipewire-rs to provide a loop that stays on its thread, buffer leases, a
  `roundtrip` call, and private `sys` bindings: `init()` stays infallible, and
  `load() -> Result<(), LoadError>` runs at setup. Call `load()` where a
  PipeWire source opens or lists, and fail that source with the `LoadError`,
  never the process. Delete `Dequeued`, `Lease`, manual loop entry, and
  `roundtrip` in `rs/moq-video/src/capture/pipewire.rs`, `pipewire/camera.rs`,
  and `pipewire/crop.rs` once ported.
- Decided 2026-12-01 (maintainer, CodeRabbit's review of
  [moq-dev/moq#10188](https://github.com/moq-dev/moq/pull/10188)): ✅ fold
  PipeWire into `capture`, which gains `kodecs-pipewire` and `ashpd` (now
  only a compile cost), and keep `pipewire = ["capture"]` as an alias marked
  for removal at the next breaking release (rejected: a separate default
  backend feature, a second public feature for one backend; making
  `pipewire` apply only with `capture`, a semver break that would sit in m2
  and hold the cut). This replaces the earlier plan to add `pipewire` to the
  defaults: `capture` stays off by default until every distribution ships
  it, and a V4L2-only capture build now also compiles ashpd's dependencies.
- moq-cli's bare `--window` and Wayland `--display` pick through the portal
  only under its own `pipewire` feature (`#[cfg(all(target_os = "linux",
  feature = "pipewire"))]` in `rs/moq-cli/src/publish.rs`). Move those video
  guards and their tests to Linux `capture`, and verify both flags on a
  `capture`-only build; moq-cli's `pipewire` keeps only its moq-audio half.
- Update the feature comments in `rs/moq-video/Cargo.toml` and
  `rs/moq-cli/Cargo.toml`, `doc/bin/cli.md`'s "links libpipewire" note, and
  `flake.nix`'s comment on why the dev shell carries pipewire (bindgen and
  pkg-config no longer need it; tests may still load it).
- Verify: `readelf -d` on a `capture` build lists no
  `libpipewire-0.3.so.0` under `NEEDED`; it starts, and lists V4L2 cameras,
  on a host without libpipewire; and portal screen capture and a PipeWire
  camera still work on a host with it.

Public API: additive. `capture` gains PipeWire sources, and `pipewire` becomes an alias for `capture`. Wire: none.

## Waiting

- moq-dev/kodecs: a `kodecs-pipewire` release after `0.1.0` ships the redesigned
  API with `sys` private. Check: `quest/m1/kodecs-pipewire/` is gone from
  `moq-dev/kodecs`'s `main`, and crates.io lists a version after `0.1.0`.

## Related

- [Linux audio off cpal](/quest/parked/cpal-alsa-runtime.md) - moq-audio's PipeWire host on the same crate
- [Audit leftover kodecs workarounds](/quest/0.22.x/kodecs-apis/README.md) - tracks adopting the redesigned kodecs APIs from moq-dev/kodecs#449
