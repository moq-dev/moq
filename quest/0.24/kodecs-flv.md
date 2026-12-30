# [M] Adopt kodecs-flv in moq-mux

## Goal

After the upstream `moq-dev/kodecs` draft PR evaluates the swap against a local checkout using an uncommitted `[patch.crates-io]` override (never committed) with a keep verdict and publishes on crates.io, delegate `moq-mux`'s MoQ-independent FLV container engine (`rs/moq-mux/src/container/flv`, ~7.8k LoC, plus any shared FLV framing in `moq-rtmp`) to the published `kodecs-flv` crate while keeping MoQ broadcast adapters and public API intact.

Non-goals: breaking `moq-mux` or `moq-rtmp` public API or wire format; re-exporting `kodecs-flv` types publicly; committing a `[patch.crates-io]` override or adopting before the upstream keep verdict and crates.io publication.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure container engines (`mp4`/`fmp4`, `mkv`, `flv`) and pure codec parsers upstream into `moq-dev/kodecs`, and evaluate each adoption against `moq` before landing (rejected: containers only; umbrella issue; landing without evaluation).

Updated 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13816](https://github.com/moq-dev/moq/issues/13816)): ✅ run the adoption evaluation first from the upstream `moq-dev/kodecs` draft PR ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) against this checkout using an uncommitted `[patch.crates-io]` override (never committed), and start adoption here only after a keep verdict and crates.io publication (rejected: updating only `parsers`/`flv`/`mkv` without `mp4`; leaving evaluation post-publication).

### Adoption & verification (`kodecs-flv 0.1.0` published 2026-12-28)

The maintainer recorded **Keep** after the [downstream FLV evaluation](https://github.com/moq-dev/kodecs/pull/688). [Version 0.1.0 shipped](https://github.com/moq-dev/kodecs/pull/776) with raw sequence-header bytes, independent of the cancelled parser extraction.

1. **Sync audit**: audit any `rs/moq-mux/src/container/flv` fixes landed here after `kodecs-flv`'s extraction point and ensure they are ported upstream first so no fix is dropped.
2. **Adoption & cleanup in `moq`**: add published `kodecs-flv` (`0.1.0`+) to workspace `Cargo.toml`, `rs/moq-mux/Cargo.toml`, and `rs/moq-rtmp/Cargo.toml` where shared (regenerating `Cargo.lock` and `rs/Cargo.nix`), rewire `container/flv` onto it (keeping `kodecs-flv` strictly internal behind `moq-mux`-owned error/config types), delete the extracted pure-FLV framing code and pure-FLV unit tests that moved to `kodecs`, and compare before/after `moq-mux` + `moq-rtmp` LoC, incremental build times, FLV/RTMP integration tests, and `containers`/`export` benches.

Public API: none (`kodecs-flv` stays internal to `moq-mux` and `moq-rtmp`). Wire: none.

## Related

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - precedent sans-IO container adoption pattern
