# [M] Adopt kodecs-flv in moq-mux

## Goal

After the upstream `moq-dev/kodecs` draft PR evaluates the swap against a local checkout using an uncommitted `[patch.crates-io]` override (never committed) with a keep verdict and publishes on crates.io, delegate `moq-mux`'s MoQ-independent FLV container engine (`rs/moq-mux/src/container/flv`, ~7.8k LoC, plus any shared FLV framing in `moq-rtmp`) to the published `kodecs-flv` crate while keeping MoQ broadcast adapters and public API intact.

Non-goals: breaking `moq-mux` or `moq-rtmp` public API or wire format; re-exporting `kodecs-flv` types publicly; committing a `[patch.crates-io]` override or adopting before the upstream keep verdict and crates.io publication.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure container engines (`mp4`/`fmp4`, `mkv`, `flv`) and pure codec parsers upstream into `moq-dev/kodecs`, and evaluate each adoption against `moq` before landing (rejected: containers only; umbrella issue; landing without evaluation).

Updated 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13816](https://github.com/moq-dev/moq/issues/13816)): ✅ run the adoption evaluation first from the upstream `moq-dev/kodecs` draft PR ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) against this checkout using an uncommitted `[patch.crates-io]` override (never committed), and start adoption here only after a keep verdict and crates.io publication (rejected: updating only `parsers`/`flv`/`mkv` without `mp4`; leaving evaluation post-publication).

### Evaluation gate & adoption

1. **Pre-publish evaluation checklist (run from the upstream `moq-dev/kodecs` draft PR)**: wire this checkout against the draft PR via an uncommitted `[patch.crates-io]` override (never committed; `moq-dev/kodecs` `AGENTS.md` forbids committing `[patch.crates-io]` overrides) and compare before/after `moq-mux` + `moq-rtmp` LoC, incremental build times, FLV/RTMP integration tests, and `containers`/`export` benches to record a keep/drop verdict before merging and publishing upstream. Note upstream ordering: `kodecs-flv` requires `kodecs-parsers` ([moq-dev/kodecs#543](https://github.com/moq-dev/kodecs/issues/543)) first, and H.265 parser support waits on [moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539).
2. **Post-publish sync audit**: once upstream records a keep verdict and publishes on crates.io, audit any `moq-mux/src/container/flv` fixes landed here after `kodecs-flv`'s extraction point and ensure they are ported upstream first so no fix is dropped.
3. **Adoption & cleanup in `moq`**: add published `kodecs-flv` to workspace `Cargo.toml`, `rs/moq-mux/Cargo.toml`, and `rs/moq-rtmp/Cargo.toml` where shared (regenerating `Cargo.lock` and `rs/Cargo.nix`), rewire `container/flv` onto it (keeping `kodecs-flv` strictly internal behind `moq-mux`-owned error/config types), delete the extracted pure-FLV framing code and pure-FLV unit tests that moved to `kodecs`, and confirm FLV/RTMP integration tests and `containers`/`export` benches stay green.

Public API: none (`kodecs-flv` stays internal to `moq-mux` and `moq-rtmp`). Wire: none.

## Waiting

- moq-dev/kodecs: [kodecs-flv extraction](https://github.com/moq-dev/kodecs/issues/542) (after [kodecs-parsers](https://github.com/moq-dev/kodecs/issues/543), with H.265 gated on [moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539)) passes its upstream draft-PR evaluation against this checkout using an uncommitted `[patch.crates-io]` override ([moq-dev/kodecs#550](https://github.com/moq-dev/kodecs/issues/550)) with a keep verdict and publishes `kodecs-flv` on crates.io

## Related

- [Adopt extracted codec bitstream and caption parsers from kodecs](/quest/0.24/kodecs-parsers.md) - upstream `kodecs-parsers` lands before `kodecs-flv`
- [Spike: fold thin MoQ media core from moq-mux into hang](/quest/0.23/hang-media-core.md) - separates thin MoQ media core from byte-stream containers
- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - precedent sans-IO container adoption pattern
