# [M] Spike: adopt kodecs-mkv in moq-mux

## Goal

Implement and evaluate as a spike delegating `moq-mux`'s MoQ-independent Matroska/WebM container engine (`rs/moq-mux/src/container/mkv`, ~10.4k LoC) to `kodecs-mkv` from `moq-dev/kodecs` while keeping MoQ broadcast adapters (`mkv::Import`, `mkv::Export`, catalog bridging) and public API intact. After implementation, evaluate workspace LoC reduction, dependency cleanup (`ebml-iterable`, `webm-iterable`), compile time, and test/benchmark parity to decide whether adopting `kodecs-mkv` is a clear net improvement before landing.

Non-goals: breaking `moq-mux`'s public API or wire format; re-exporting `kodecs-mkv` types publicly; landing without a post-implementation improvement verdict.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure container engines (`mp4`/`fmp4`, `mkv`, `flv`) and pure codec parsers upstream into `moq-dev/kodecs`, and run each adoption in `moq` as a spike evaluated after implementation before landing (rejected: containers only; umbrella issue; landing without evaluation).

### Spike scope & evaluation

1. Audit any `moq-mux/src/container/mkv` fixes landed after `kodecs-mkv`'s extraction point and ensure they are ported upstream first.
2. Add `kodecs-mkv` to workspace `Cargo.toml` and `rs/moq-mux/Cargo.toml`, rewire `container/mkv` onto it (keeping `kodecs-mkv` strictly internal behind `moq-mux`-owned error/config types), remove direct `ebml-iterable`/`webm-iterable` usage from `moq-mux`, and delete the extracted pure-MKV modules and unit tests that moved to `kodecs`.
3. **Post-implementation evaluation (keep/drop verdict)**: compare before/after `moq-mux` LoC, incremental build times, `moq-mux` / `moq-cli` MKV integration tests, and `containers`/`export` benches. Land only if the swap is a clear net improvement.

Public API: none (`kodecs-mkv` stays internal to `moq-mux`). Wire: none.

## Waiting

- moq-dev/kodecs: [kodecs-mkv extraction](https://github.com/moq-dev/kodecs/issues/541) ships a published `kodecs-mkv` crate on crates.io

## Related

- [Spike: fold thin MoQ media core from moq-mux into hang](/quest/0.23/hang-media-core.md) - separates thin MoQ media core from byte-stream containers
- [Adopt kodecs-mpegts in moq-mux](/quest/0.24/kodecs-mpegts.md) - precedent sans-IO container adoption pattern
