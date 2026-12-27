# [M] Adopt kodecs-mkv in moq-mux

## Goal

After the upstream `moq-dev/kodecs` draft PR evaluates the swap against a local checkout using an uncommitted `[patch.crates-io]` override (never committed) with a keep verdict and publishes on crates.io, delegate `moq-mux`'s MoQ-independent Matroska/WebM container engine (`rs/moq-mux/src/container/mkv`, ~10.4k LoC) to the published `kodecs-mkv` crate while keeping MoQ broadcast adapters (`mkv::Import`, `mkv::Export`, catalog bridging) and public API intact.

Non-goals: breaking `moq-mux`'s public API or wire format; re-exporting `kodecs-mkv` types publicly; committing a `[patch.crates-io]` override or adopting before the upstream keep verdict and crates.io publication.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure container engines (`mp4`/`fmp4`, `mkv`, `flv`) and pure codec parsers upstream into `moq-dev/kodecs`, and evaluate each adoption against `moq` before landing (rejected: containers only; umbrella issue; landing without evaluation).

Updated 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13816](https://github.com/moq-dev/moq/issues/13816)): ✅ run the adoption evaluation first from the upstream `moq-dev/kodecs` draft PR ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) against this checkout using an uncommitted `[patch.crates-io]` override (never committed), and start adoption here only after a keep verdict and crates.io publication (rejected: updating only `parsers`/`flv`/`mkv` without `mp4`; leaving evaluation post-publication).

### Evaluation gate & adoption

1. **Pre-publish evaluation checklist (run from the upstream `moq-dev/kodecs` draft PR)**: wire this checkout against the draft PR via an uncommitted `[patch.crates-io]` override (never committed; `moq-dev/kodecs` `AGENTS.md` forbids committing `[patch.crates-io]` overrides) and compare before/after `moq-mux` LoC, dependency cleanup (`ebml-iterable`, `webm-iterable`), incremental build times, `moq-mux` / `moq-cli` MKV integration tests, and `containers`/`export` benches to record a keep/drop verdict before merging and publishing upstream. Note upstream ordering: `kodecs-mkv` requires `kodecs-parsers` ([moq-dev/kodecs#543](https://github.com/moq-dev/kodecs/issues/543)) first, and H.265 parser support waits on [moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539).
2. **Post-publish sync audit**: once upstream records a keep verdict and publishes on crates.io, audit any `moq-mux/src/container/mkv` fixes landed here after `kodecs-mkv`'s extraction point and ensure they are ported upstream first so no fix is dropped.
3. **Adoption & cleanup in `moq`**: add published `kodecs-mkv` to workspace `Cargo.toml` and `rs/moq-mux/Cargo.toml` (regenerating `Cargo.lock` and `rs/Cargo.nix`), rewire `container/mkv` onto it (keeping `kodecs-mkv` strictly internal behind `moq-mux`-owned error/config types), remove direct `ebml-iterable`/`webm-iterable` usage from `moq-mux`, delete the extracted pure-MKV modules and unit tests that moved to `kodecs`, and confirm `moq-mux` / `moq-cli` MKV integration tests and `containers`/`export` benches stay green.

Public API: none (`kodecs-mkv` stays internal to `moq-mux`). Wire: none.

## Waiting

- moq-dev/kodecs: [kodecs-mkv extraction](https://github.com/moq-dev/kodecs/issues/541) (after [kodecs-parsers](https://github.com/moq-dev/kodecs/issues/543), with H.265 gated on [moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539)) passes its upstream draft-PR evaluation against this checkout using an uncommitted `[patch.crates-io]` override ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) with a keep verdict and publishes `kodecs-mkv` on crates.io

## Related

- [Adopt extracted codec bitstream and caption parsers from kodecs](/quest/0.24/kodecs-parsers.md) - upstream `kodecs-parsers` lands before `kodecs-mkv`
- [Spike: fold thin MoQ media core from moq-mux into hang](/quest/0.23/hang-media-core.md) - separates thin MoQ media core from byte-stream containers
- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - precedent sans-IO container adoption pattern
