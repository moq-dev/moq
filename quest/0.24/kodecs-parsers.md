# [M] Spike: adopt extracted codec bitstream and caption parsers from kodecs

## Goal

Implement and evaluate as a spike delegating `moq-mux`'s (or `hang`'s, after [hang-media-core](/quest/0.23/hang-media-core.md)) MoQ-independent codec bitstream, config-record, and caption parsers (`codec/{aac,av1,annexb,cea608,flac,vp8,vp9,ac3,eac3,mp2,mp3,color,spatial}` and Annex-B/H.264/H.265/Opus helpers) to published `moq-dev/kodecs` crates while keeping MoQ catalog translation, track importers, and public API intact. After implementation, evaluate workspace LoC reduction, dependency cleanup (`scuffle-av1`, `bitstream-io`), compile time, and codec/caption test parity to decide whether adopting the extracted parsers is a clear net improvement before landing.

Non-goals: breaking public APIs or catalog formats; re-exporting `kodecs-*` types publicly; landing without a post-implementation improvement verdict.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure codec bitstream and caption parsers upstream into `moq-dev/kodecs` alongside pure containers, and run the adoption in `moq` as a spike evaluated after implementation before landing (rejected: containers only; umbrella issue; landing without evaluation).

### Spike scope & evaluation

1. Audit any `codec/` fixes landed after upstream extraction and ensure they are ported to `moq-dev/kodecs` first.
2. Add/bump the published `kodecs-*` crates in workspace `Cargo.toml`, rewire `codec/` onto them (converting errors and config structs into MoQ-owned types so upstream `0.x` bumps never break semver), drop replaced third-party parsers (`scuffle-av1`, direct `bitstream-io` usage where subsumed), and delete extracted pure-parser code and unit tests that moved to `kodecs`.
3. **Post-implementation evaluation (keep/drop verdict)**: compare before/after LoC, dependency tree, incremental build times, `parameter_sets` benchmarks, and full codec/caption test suites (`test/cc608`, `moq-mux`, `moq-video`, `moq-audio`). Land only if the swap is a clear net improvement.

Public API: none (`kodecs-*` stays internal). Wire: none.

## Waiting

- moq-dev/kodecs: [pure codec bitstream and caption parser extraction](https://github.com/moq-dev/kodecs/issues/543) ships published `kodecs-*` crate versions on crates.io

## Related

- [Spike: fold thin MoQ media core from moq-mux into hang](/quest/0.23/hang-media-core.md) - determines whether codec descriptors live in `hang` or `moq-mux` when this adopts them
- [Adopt kodecs-mpegts in moq-mux](/quest/0.24/kodecs-mpegts.md) - precedent sans-IO `kodecs` adoption pattern
