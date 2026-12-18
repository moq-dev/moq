# [S] Clean up unpublished moq-transcode config and CLI rung syntax

## Goal

Before the `0.22.x` patch release, `moq-transcode` makes codec-fallback ladder policy explicit (no action-at-a-distance from `Rung::codec: Option<Codec>`), fails fast when both `Config::linger > 0` and `Config::sessions` are set instead of silently zeroing `linger`, replaces the unpublished positional `::` CLI extensions on `--rung` and `--audio-rung` with explicit `key=value` syntax (while continuing to accept the released two-field `size:bitrate` shorthand on `--rung`), and documents Linux `AudioRung` as Opus-only until clean-room `kodecs-aac` lands.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ fix `Rung::codec` action-at-a-distance ([moq-dev/moq#12377](https://github.com/moq-dev/moq/pull/12377)), fail fast on `Config::linger` + `Config::sessions` ([moq-dev/moq#12104](https://github.com/moq-dev/moq/pull/12104)), switch unpublished `--rung` `:codec[:fps]` extensions and `--audio-rung` from positional `::` syntax to `key=value` while preserving the `0.22.0` two-field `size:bitrate` `--rung` syntax, and keep `AudioRung` ([moq-dev/moq#11924](https://github.com/moq-dev/moq/pull/11924)) documenting Linux as Opus-only until `kodecs-aac` lands (rejected: reverting `AudioRung`; keeping positional `::` syntax or silent `linger` zeroing; breaking released `size:bitrate` scripts in `0.22.x`).

Steps:
- **`Rung` fallback policy (`rs/moq-transcode/src/ladder.rs`)**: remove the hidden global mode flip where setting `Rung::codec = Some(_)` on any single rung changes same-size/bitrate-undercut filtering for `None` rungs across the whole ladder. Make `codec` / fallback eligibility explicit on `Rung` (or `Ladder`), keeping `Rung::codec` and `Rung::max_framerate` clear and local in effect.
- **Fail fast on `linger` + `sessions` (`rs/moq-transcode/src/config.rs`)**: return an error from `Transcoder::new` when `config.linger > Duration::ZERO && config.sessions.is_some()` instead of silently zeroing `linger` in `effective_linger()`.
- **CLI `key=value` syntax (`rs/moq-cli/src/transcode.rs`)**: keep accepting the released `0.22.0` two-field `size:bitrate` form on `--rung` (for example `--rung 720:2500000`), drop the unpublished positional `:codec[:fps]` suffix (`720:2500000::30`), and accept unambiguous `key=value` pairs for `--rung` (using `size=` for short-side pixels, for example `size=720,bitrate=2500000,fps=30,codec=h264`) and `--audio-rung` (replacing polymorphic `opus:mono` / `opus:96000:2` / `opus::2` with `codec=opus,bitrate=96000,layout=stereo`), keeping clear validation errors on unknown/duplicate keys. Update `doc/bin/cli.md` and `rs/moq-cli` tests.
- **Linux `AudioRung` documentation**: document clearly in `rs/moq-transcode` rustdoc and `doc/bin/cli.md` that AAC audio rungs require platform encoders (macOS/Windows) and Linux currently supports Opus only until `kodecs-aac` ships.
- Verify `just api-diff --deny --changed=origin/release rust` passes cleanly (`Rung::codec`, `Rung::max_framerate`, `Config::linger`, `Config::audio`, `AudioRung` are all unpublished) and existing `size:bitrate` `--rung` CLI tests continue passing.

Public API: reshapes unpublished `moq-transcode` `Rung`/`Config` behavior and unpublished `moq transcode` `--rung`/`--audio-rung` CLI syntax (preserving `0.22.0` `size:bitrate` `--rung` compatibility). Wire: none.
