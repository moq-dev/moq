# [M] Drop moq-audio CLAP/VST3 plugin host, feature-gate built-in filters, and fix capture clock

## Goal

`moq-audio` no longer ships out-of-process CLAP/VST3 DAW plugin hosting, binary IPC, or native GUI plugin editors (leaving built-in `Suppress`/`Gate`/`Compressor`/`Limiter`/`Duck` filters intact behind an opt-in `filter` Cargo feature so `nnnoiseless` does not compile into default server/transcode builds, while keeping `sonora` unconditional for the shipped `moq_audio::aec` module), and `publish_capture` no longer silently overwrites an explicit `options.encode.clock = Some(Clock::Samples)` without breaking `0.22.0` `Options::default()` callers.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit):
- ✅ Delete CLAP/VST3 plugin host (`filter::plugin`, editors, `plugin_host` binary) from [moq-dev/moq#11026](https://github.com/moq-dev/moq/pull/11026) and [moq-dev/moq#12339](https://github.com/moq-dev/moq/pull/12339) and feature-gate built-in `filter` + `nnnoiseless` behind an opt-in `filter` feature (keeping `sonora` unconditional because the shipped `moq_audio::aec` module uses it) (rejected: deleting all of `moq_audio::filter`, which `moq-dev/studio` still consumes for built-in filters; keeping CLAP/VST3 plugin hosting, which `moq-dev/studio` already rejected on 2026-12-10).
- ✅ Fix `publish_capture` silent `options.encode.clock` overwrite ([moq-dev/moq#11027](https://github.com/moq-dev/moq/pull/11027)) by making the unpublished `Options::clock` field `Option<Clock>` (default `None`), while leaving `moq import capture`'s already-shipped `--video on` / `--audio demand` CLI defaults unchanged in `0.22.x` (rejected: leaving silent overwrite; breaking `0.22.0` `Options::default()` callers or released CLI defaults).

Steps:
- Delete `rs/moq-audio/src/filter/plugin.rs`, `rs/moq-audio/src/filter/plugin/`, `rs/moq-audio/src/bin/plugin_host.rs`, `rs/moq-audio/examples/test_plugins/`, and plugin variants/methods (`Filter::Plugin`, `filter::Plugin`, `Chain::editor`, `Chain::state`, `Chain::status` plugin states, `Status`) plus `plugin-host` feature and its dependencies (`clack-*`, `vst3`, `libloading`, `x11rb`, Win32/AppKit plugin-editor deps) from `rs/moq-audio/Cargo.toml` and workspace lockfiles/CI.
- Gate `pub mod filter` and its `nnnoiseless` dependency behind an opt-in `filter` Cargo feature in `rs/moq-audio/Cargo.toml` (not in default features), keeping `sonora` unconditional so the shipped `moq_audio::aec` module continues compiling by default. Remove the `#[allow(dead_code)]` workaround and verify default/server builds (`moq-transcode`, `moq-cli` without `filter` if applicable) drop `nnnoiseless`.
- In `rs/moq-audio/src/encode/producer.rs` and `rs/moq-audio/src/encode/capture.rs`, change the unpublished `Options::clock` field from `Clock` to `Option<Clock>` (default `None`, which resolves to `Clock::Samples` in `Producer::new` and `Clock::Host` in `publish_capture`), and fail loudly in `publish_capture` if the caller explicitly sets `Some(Clock::Samples)` instead of silently overwriting it. This keeps `0.22.0` `Capture::encode` (`Options::default()`) callers working without breaking compatibility.
- Run `just api-diff --deny --changed=origin/release rust` to confirm `0.22.0` compatibility (`filter` and `encode::Clock` / `Options::clock` are unpublished). Note: `Error::Unsupported` and `Error::UnsupportedConfig` already shipped in `0.22.0`, so leave `moq_audio::Error` unchanged.

Public API: removes unpublished `moq_audio::filter::plugin` / `Filter::Plugin`, feature-gates unpublished `moq_audio::filter`, and changes unpublished `encode::Options::clock` to `Option<Clock>` so `publish_capture` rejects explicit `Some(Clock::Samples)`. Wire: none.
