# [M] Adopt extracted codec bitstream and caption parsers from kodecs

## Goal

After the upstream `moq-dev/kodecs` draft PR evaluates the swap against a local checkout using an uncommitted `[patch.crates-io]` override (never committed) with a keep verdict and publishes on crates.io, delegate `moq-mux`'s (or `hang`'s, after [hang-media-core](/quest/0.23/hang-media-core.md)) MoQ-independent codec bitstream, config-record, and caption parsers (`codec/{aac,av1,annexb,cea608,flac,vp8,vp9,ac3,eac3,mp2,mp3,color,spatial}` and Annex-B/H.264/H.265/Opus helpers) to the published `moq-dev/kodecs` crates while keeping MoQ catalog translation, track importers, and public API intact.

Non-goals: breaking public APIs or catalog formats; re-exporting `kodecs-*` types publicly; committing a `[patch.crates-io]` override or adopting before the upstream keep verdict and crates.io publication.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure codec bitstream and caption parsers upstream into `moq-dev/kodecs` alongside pure containers, and evaluate the adoption against `moq` before landing (rejected: containers only; umbrella issue; landing without evaluation).

Updated 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13816](https://github.com/moq-dev/moq/issues/13816)): ✅ run the adoption evaluation first from the upstream `moq-dev/kodecs` draft PR ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) against this checkout using an uncommitted `[patch.crates-io]` override (never committed), and start adoption here only after a keep verdict and crates.io publication (rejected: updating only `parsers`/`flv`/`mkv` without `mp4`; leaving evaluation post-publication).

### Evaluation gate & adoption

1. **Pre-publish evaluation checklist (run from the upstream `moq-dev/kodecs` draft PR)**: wire this checkout against the draft PR via an uncommitted `[patch.crates-io]` override (never committed; `moq-dev/kodecs` `AGENTS.md` forbids committing `[patch.crates-io]` overrides) and compare before/after LoC, dependency tree (`scuffle-av1`, `bitstream-io`), incremental build times, `parameter_sets` benchmarks, and full codec/caption test suites (`test/cc608`, `moq-mux`, `moq-video`, `moq-audio`) to record a keep/drop verdict before merging and publishing upstream. Note upstream ordering: H.265 parser extraction waits on [moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539), and upstream `kodecs-flv` and `kodecs-mkv` require `kodecs-parsers` first (while `kodecs-mp4` proceeds independently and reuses `#543` parsers where available per [moq-dev/kodecs#551](https://github.com/moq-dev/kodecs/pull/551)).
2. **Post-publish sync audit**: once upstream records a keep verdict and publishes on crates.io, audit any `codec/` fixes landed here after upstream extraction and ensure they are ported to `moq-dev/kodecs` first so no fix is dropped.
3. **Adoption & cleanup in `moq`**: add/bump the published `kodecs-*` crates in workspace `Cargo.toml` (regenerating `Cargo.lock` and `rs/Cargo.nix`), rewire `codec/` onto them (converting errors and config structs into MoQ-owned types so upstream `0.x` bumps never break semver), drop replaced third-party parsers (`scuffle-av1`, direct `bitstream-io` usage where subsumed), delete extracted pure-parser code and unit tests that moved to `kodecs`, and confirm `test/cc608`, `moq-mux`, `moq-video`, `moq-audio`, and `parameter_sets` benchmarks stay green.

Public API: none (`kodecs-*` stays internal). Wire: none.

## Waiting

- moq-dev/kodecs: [pure codec bitstream and caption parser extraction](https://github.com/moq-dev/kodecs/issues/543) (H.265 gated on [moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539)) passes its upstream draft-PR evaluation against this checkout using an uncommitted `[patch.crates-io]` override ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) with a keep verdict and publishes the `kodecs-*` crate versions on crates.io

## Related

- [Spike: fold thin MoQ media core from moq-mux into hang](/quest/0.23/hang-media-core.md) - determines whether codec descriptors live in `hang` or `moq-mux` when this adopts them
- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - precedent sans-IO `kodecs` adoption pattern
