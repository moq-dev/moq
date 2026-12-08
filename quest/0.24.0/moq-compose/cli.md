# [M] Add moq compose CLI subcommand behind the compose Cargo feature

## Goal

`rs/moq-cli` exposes a `moq compose` subcommand behind an opt-in `compose` Cargo feature (matching `transcode`, `play`, and `capture`) that bakes either an existing `compose.json` broadcast (`--source`) or a live room prefix (`--room`) into a single `.hang` output broadcast via `rs/moq-compose`, documented in `doc/bin/cli.md`. Non-goals: turning `compose` on in the default minimal `moq-cli` build or adding RTMP/HLS transport code inside `moq compose` (pipe or connect existing `moq export` commands instead).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`, matching the 2026-10-26 `studio/compose/server.md` decision): ✅ expose `moq compose` as its own subcommand behind an opt-in `compose` Cargo feature rather than a mode of `moq transcode` (rejected: folding into `moq transcode`).

- Add an opt-in `compose` feature in `rs/moq-cli/Cargo.toml` depending on `moq-compose`, plus `rs/moq-cli/src/compose.rs`.
- Support two mutually exclusive input modes: `--source <broadcast>` (reads `compose.json` from an announced composition broadcast) and `--room <prefix>` (runs `moq_compose::room` auto-grid/stage layout with optional `--publish-compose <broadcast>`).
- Expose output sizing and encoding flags (`--width`, `--height`, `--fps`, `--video-codec`, `--video-bitrate`, `--audio-codec`, `--audio-bitrate`, `--layout-mode`), plus clean SIGINT/SIGTERM drain matching `moq transcode`.
- Document `moq compose` in `doc/bin/cli.md` and add CLI integration tests exercising both `--source` and `--room` modes.

Public API: additive `moq compose` CLI subcommand and `compose` Cargo feature on `moq-cli`. Wire: none.

## Required

- [Headless rs/moq-compose library baking compose.json into a .hang broadcast](/quest/0.24.0/moq-compose/baker.md) - backs `--source` mode
- [Dynamic room auto-grid compose.json generator in rs/moq-compose](/quest/0.24.0/moq-compose/room-layout.md) - backs `--room` mode
