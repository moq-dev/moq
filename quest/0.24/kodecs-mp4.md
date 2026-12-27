# [L] Adopt kodecs-mp4 in moq-mux

## Goal

After the upstream `moq-dev/kodecs` draft PR evaluates the swap against a local checkout using an uncommitted `[patch.crates-io]` override (never committed) with a keep verdict and publishes on crates.io, delegate `moq-mux`'s MoQ-independent fMP4/CMAF, MP4, and ISOBMFF container engine (`rs/moq-mux/src/container/{fmp4,mp4,isobmff}`, ~29.8k LoC) to the published `kodecs-mp4` crate while keeping MoQ broadcast adapters (`Import`, `Export`, `Muxer` shells and catalog bridging) and public API intact.

Non-goals: breaking `moq-mux`'s public API or wire format; re-exporting `kodecs-mp4` types publicly; committing a `[patch.crates-io]` override or adopting before the upstream keep verdict and crates.io publication.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure container engines (`mp4`/`fmp4`, `mkv`, `flv`) and pure codec parsers upstream into `moq-dev/kodecs` (joining `kodecs-mpegts`), and evaluate each adoption against `moq` before landing (rejected: containers only; umbrella issue; landing without evaluation).

Updated 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13816](https://github.com/moq-dev/moq/issues/13816)): ✅ run the adoption evaluation first from the upstream `moq-dev/kodecs` draft PR ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) against this checkout using an uncommitted `[patch.crates-io]` override (never committed), and start adoption here only after a keep verdict and crates.io publication (rejected: updating only `parsers`/`flv`/`mkv` without `mp4`; leaving evaluation post-publication).

### Evaluation gate & adoption

1. **Pre-publish evaluation checklist (run from the upstream `moq-dev/kodecs` draft PR)**: wire this checkout against the draft PR via an uncommitted `[patch.crates-io]` override (never committed; `moq-dev/kodecs` `AGENTS.md` forbids committing `[patch.crates-io]` overrides) and compare before/after `moq-mux` LoC, `mp4-atom` dependency surface, incremental build times, `moq-mux` / `moq-hls` / `moq-cli` integration and fuzz suites, and `just bench` (`containers`, `export`) to record a keep/drop verdict before merging and publishing upstream. Note upstream ordering: unlike `kodecs-flv` and `kodecs-mkv`, `kodecs-mp4` does not block on `kodecs-parsers` ([moq-dev/kodecs#543](https://github.com/moq-dev/kodecs/issues/543)) or H.265 ([moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539)): per upstream `quest/m2/kodecs-mp4/{fmp4,writer}.md` ([moq-dev/kodecs#551](https://github.com/moq-dev/kodecs/pull/551)), `kodecs-mp4` reuses `#543` parser crates where available while leaving `moq-mux`'s remaining `mp4-atom` codec config callers (`rs/moq-mux/src/codec/{h264,h265,av1,vp8,vp9}` and `rs/moq-mux/src/container/mkv/import.rs`) untouched until `#543` lands, so this evaluation does not block on deleting `mp4-atom` from `moq-mux/Cargo.toml`.
2. **Post-publish sync audit**: once upstream records a keep verdict and publishes on crates.io, audit any `moq-mux/src/container/{fmp4,mp4,isobmff}` fixes landed here after `kodecs-mp4`'s extraction point and ensure they are ported upstream first so no fix is dropped.
3. **Adoption & cleanup in `moq`**: add published `kodecs-mp4` to workspace `Cargo.toml` and `rs/moq-mux/Cargo.toml` (regenerating `Cargo.lock` and `rs/Cargo.nix`), rewire `container/{fmp4,mp4,isobmff}` onto it (keeping `kodecs-mp4` strictly internal behind `moq-mux`-owned error/config types), delete the extracted pure-ISOBMFF code and pure-MP4 unit tests that moved to `kodecs`, and confirm `moq-mux` / `moq-hls` / `moq-cli` integration suites and `containers`/`export` benches stay green.

Public API: none (`kodecs-mp4` stays internal to `moq-mux`). Wire: none.

## Waiting

- moq-dev/kodecs: [kodecs-mp4 extraction](https://github.com/moq-dev/kodecs/issues/540) passes its upstream draft-PR evaluation against this checkout using an uncommitted `[patch.crates-io]` override ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) with a keep verdict and publishes `kodecs-mp4` on crates.io covering `fmp4`, `mp4`, and `isobmff`

## Related

- [Adopt extracted codec bitstream and caption parsers from kodecs](/quest/0.24/kodecs-parsers.md) - independent upstream ordering (`kodecs-mp4` reuses `#543` parsers where available; `#543` later migrates `moq-mux`'s remaining `mp4-atom` codec config callers)
- [Spike: fold thin MoQ media core from moq-mux into hang](/quest/0.23/hang-media-core.md) - separates thin MoQ media core from byte-stream containers
- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - precedent sans-IO container adoption pattern
