# [S] Unify moq-webrtc Client and feature-gate Server::feed behind demux

## Goal

Feature-gate `moq-webrtc`'s `moq-tokio` dependency behind an optional `demux = ["dep:moq-tokio"]` feature (used only by `Server::feed` for UDP port demuxing) so pure WebRTC-to-MoQ embedders avoid pulling `moq-tokio`, `kuic`, and `reqwest`, and unify `moq_webrtc::Client` onto one consistent `Client::new(Config)` + `pull(Pull)` / `publish(Push)` shape mirroring the other gateways (`moq-rtmp`, `moq-srt`).

Non-goals: changing WHIP/WHEP HTTP semantics or ICE/DTLS/SRTP wire behavior.

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ feature-gate `moq-webrtc/demux = ["dep:moq-tokio"]` and unify `moq_webrtc::Client` onto one coherent shape in `0.23.0` (rejected: keeping unconditional `moq-tokio` on `moq-webrtc` and fragmented `Client` constructors).

Steps:

1. **Feature-gate `moq-tokio` (`rs/moq-webrtc/Cargo.toml`, `rs/moq-webrtc/src/`)**:
   - Make `moq-tokio` optional behind `demux = ["dep:moq-tokio"]` (enabled in `default = ["demux"]` or enabled explicitly by `moq-cli` / `moq-relay` callers, matching workspace `default-features = false` convention).
   - Gate `Server::feed` (and its UDP demux helper) behind `#[cfg(feature = "demux")]`.
   - Confirm `cargo tree -p moq-webrtc --no-default-features -e normal` contains zero `moq-tokio` / `kuic` dependency.
2. **Unify `moq_webrtc::Client` (`rs/moq-webrtc/src/client.rs`, `rs/moq-webrtc/src/lib.rs`)**:
   - Audit `moq_webrtc::Client` constructors and pull/publish entry points (`whip`/`whep`/`pull`/`publish` variants and ad-hoc parameter tuples) and unify them into `Client::new(Config)` with structured `Pull` / `Push` configs (matching `moq-rtmp` and `moq-srt`), deriving `PartialEq` where fields are pure data and marking public config structs `#[non_exhaustive]`.
3. **Update callers, lockfiles, and verify**:
   - Update `rs/moq-cli`, `rs/moq-webrtc` tests, `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`.
   - Mark the PR title with `!`, document migration under `## Impact`, and run `just check`, `just rs features`, and `just api-diff`.

Public API: breaking in `moq-webrtc` (`demux` feature gate on `Server::feed` for `default-features = false` callers, and unified `Client` / `Pull` / `Push` API). Wire: none.
