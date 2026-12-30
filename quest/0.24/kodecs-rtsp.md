# [M] Adopt kodecs-rtsp to replace retina in moq-rtsp

## Goal

After the upstream `moq-dev/kodecs` draft PR for `kodecs-rtsp` ([moq-dev/kodecs#574](https://github.com/moq-dev/kodecs/issues/574)) passes its pre-publish evaluation against `rs/moq-rtsp` using an uncommitted `[patch.crates-io]` override (never committed) with a keep verdict and publishes on crates.io, replace `retina` in `rs/moq-rtsp` with `kodecs-rtsp`, eliminating `jiff` (with default `tzdb-concatenated`) and 9 duplicate crate major versions (`rand 0.8` / `rand_core 0.6` / `getrandom 0.2`, `socket2 0.5`, `base64 0.22`, and `http-auth` -> `digest 0.10` / `block-buffer 0.10` / `crypto-common 0.1` / `cpufeatures 0.2` / `sha2 0.10` / `md-5 0.10`) from downstream builds while keeping `moq-rtsp`'s public API intact and adding RFC 7587 Opus ingest.

Non-goals: breaking `moq-rtsp`'s public API (`Client`, `Config`, `End`, `Finished`, `Error`); re-exporting `kodecs-rtsp` types publicly; committing a `[patch.crates-io]` override or adopting before the upstream keep verdict and crates.io publication.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation & dep trims): ✅ replace `retina` with a lean sans-IO `kodecs-rtsp` crate in `moq-dev/kodecs` ([moq-dev/kodecs#574](https://github.com/moq-dev/kodecs/issues/574), per `AGENTS.md`'s preference for `kodecs-*` media protocols) gated on pre-publish evaluation against `rs/moq-rtsp` and crates.io publication (rejected: modernizing `retina` upstream; dropping `#14059`).

### Adoption & verification (`kodecs-rtsp 0.1.0` published 2026-12-28)

The [RTSP evaluation](https://github.com/moq-dev/kodecs/pull/753) recorded **Keep** under delegated AFK authority after 35 downstream tests and nine ingest benchmarks passed. [Version 0.1.0 shipped](https://github.com/moq-dev/kodecs/pull/776).

1. **Adoption & cleanup in `moq`**:
   - Replace `retina` with published `kodecs-rtsp` (`0.1.0`+) in root `Cargo.toml` and `rs/moq-rtsp/Cargo.toml`, keeping `kodecs-rtsp` strictly internal behind `moq-rtsp`'s `Client`, `Config`, `End`, `Finished`, and `Error` types.
   - Rewire `rs/moq-rtsp/src/client.rs`, `error.rs`, and `fuzz.rs` onto `kodecs-rtsp` (and wire `audio/opus` into `moq-mux` if [Ingest Opus audio from RTSP cameras in moq-rtsp](/quest/0.24/rtsp-opus-ingest.md) has not already landed, closing `#10200` if superseded), verifying full RTSP lifecycle, H.264/H.265 Annex-B access units, AAC and Opus depacketization, RTCP SR wall-clock placement, and credential/SDP redaction.
   - Remove retina-specific redaction workarounds (`rs/moq-rtsp/src/error.rs:58-97` and `rs/moq-tokio/src/log.rs:321` `hides_camera_urls` if nothing else in the workspace logs under `retina::client`).
   - Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`, confirm `cargo tree -p moq-rtsp -e normal` drops `retina`, `jiff`, `rand 0.8`, `socket2 0.5`, `base64 0.22`, and `digest 0.10`, and run `just api-diff`, `rtsp_ingest` benchmark, and `just ci`.

Public API: none (`kodecs-rtsp` stays internal to `moq-rtsp`). Wire: none.

## Closes

- [#14059](https://github.com/moq-dev/moq/issues/14059)

## Related

- [Ingest Opus audio from RTSP cameras in moq-rtsp](/quest/0.24/rtsp-opus-ingest.md) - superseded if RFC 7587 Opus ingest lands via `kodecs-rtsp` first
- [Adopt kodecs-flv in moq-mux](/quest/0.24/kodecs-flv.md) - precedent pre-publish evaluation + crates.io adoption gate
- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - precedent sans-IO `kodecs-*` adoption pattern
