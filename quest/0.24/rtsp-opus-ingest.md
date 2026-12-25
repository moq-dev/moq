# [S] Ingest Opus audio from RTSP cameras in moq-rtsp

## Goal

`moq-rtsp` bumps `retina` to `0.4.22` (or newer) and ingests `audio/opus` streams from RTSP cameras into `moq-mux` (including Opus-only sessions), instead of skipping them or returning `Error::NoSupportedStream`.

Non-goals: writing a custom RFC 7587 RTP Opus depacketizer or breaking public `moq-rtsp` APIs.

## Plan

Tracked in [moq-dev/moq#10200](https://github.com/moq-dev/moq/issues/10200).

Decided 2026-12-02 (maintainer, `/quest-import` of `#10200`): ✅ bump the workspace MSRV to Rust `1.96` in rust-1-96-msrv and adopt `retina 0.4.22` rather than writing a local RFC 7587 depacketizer.

Steps:
- Bump `retina` in `rs/moq-rtsp/Cargo.toml` to `0.4.22+` (regenerating `rs/Cargo.nix` / `workspace-hack`).
- Match `("audio", "opus")` in `Client::pull` (`rs/moq-rtsp/src/client.rs`), map its SDP parameters to `moq-mux` Opus track config, and forward depacketized frames.
- Add unit/integration tests covering H.264+Opus and Opus-only RTSP sessions.

Public API: none. Wire: none.

## Closes

- [#10200](https://github.com/moq-dev/moq/issues/10200)

## Related

- [Adopt kodecs-rtsp to replace retina in moq-rtsp](/quest/0.24/kodecs-rtsp.md) - supersedes this `retina` bump if RFC 7587 Opus ingest lands in `kodecs-rtsp` first
