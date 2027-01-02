# [L] Adopt kodecs-mp4 in moq-mux

## Goal

After the upstream `moq-dev/kodecs` draft PR evaluates the swap against a local checkout using an uncommitted `[patch.crates-io]` override (never committed) with a keep verdict and publishes on crates.io, delegate `moq-mux`'s MoQ-independent fMP4/CMAF, MP4, and ISOBMFF container engine (`rs/moq-mux/src/container/{fmp4,mp4,isobmff}`, ~29.8k LoC) to the published `kodecs-mp4` crate while keeping MoQ broadcast adapters (`Import`, `Export`, `Muxer` shells and catalog bridging) and public API intact.

Non-goals: breaking `moq-mux`'s public API or wire format; re-exporting `kodecs-mp4` types publicly; committing a `[patch.crates-io]` override or adopting before the upstream keep verdict and crates.io publication.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure container engines (`mp4`/`fmp4`, `mkv`, `flv`) and pure codec parsers upstream into `moq-dev/kodecs` (joining `kodecs-mpegts`), and evaluate each adoption against `moq` before landing (rejected: containers only; umbrella issue; landing without evaluation).

Updated 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13816](https://github.com/moq-dev/moq/issues/13816)): ✅ run the adoption evaluation first from the upstream `moq-dev/kodecs` draft PR ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) against this checkout using an uncommitted `[patch.crates-io]` override (never committed), and start adoption here only after a keep verdict and crates.io publication (rejected: updating only `parsers`/`flv`/`mkv` without `mp4`; leaving evaluation post-publication).

### Adoption & verification (`kodecs-mp4 0.1.0` published 2026-12-28)

The [first evaluation](https://github.com/moq-dev/kodecs/pull/765) rejected the swap. The [repeat evaluation](https://github.com/moq-dev/kodecs/pull/772) recorded **Keep** after the HLS packaging bytes and error assertions matched. [Version 0.1.0 shipped](https://github.com/moq-dev/kodecs/pull/776). Retain `mp4-atom` for the codec configuration and MKV callers in `moq-mux`.

1. **Sync audit**: audit any `rs/moq-mux/src/container/{fmp4,mp4,isobmff}` fixes landed here after `kodecs-mp4`'s extraction point and ensure they are ported upstream first so no fix is dropped.
2. **Adoption & cleanup in `moq`**: add published `kodecs-mp4` (`0.1.0`+) to workspace `Cargo.toml` and `rs/moq-mux/Cargo.toml` (regenerating `Cargo.lock`), rewire `container/{fmp4,mp4,isobmff}` onto it (keeping `kodecs-mp4` strictly internal behind `moq-mux`-owned error/config types), delete the extracted pure-ISOBMFF code and pure-MP4 unit tests that moved to `kodecs`, and confirm `moq-mux` / `moq-hls` / `moq-cli` integration suites and `containers`/`export` benches stay green.
3. **Preserve `kodecs-mp4`'s vectored fragment floor**: `kodecs_mp4::fmp4::Muxer::fragment` already emits vectored slices (`[moof+mdat header, sample0, ...]`), replacing legacy `rs/moq-mux/src/container/fmp4/mod.rs:436-518`'s byte-by-byte `.flat_map().collect()`, double `moof` encode, and double `mdat` copy. When wiring the `moq-mux` adapter, avoid reintroducing extra payload copies or un-preallocated `Vec` growth (pre-size once where a contiguous buffer is required, or stream vectored chunks directly), and report before/after fragment allocations and throughput in `containers`/`export` benches against the 0–1× copy floor.

Public API: none (`kodecs-mp4` stays internal to `moq-mux`). Wire: none.
