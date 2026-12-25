# [M] Spike: adopt kodecs-flv in moq-mux

## Goal

Implement and evaluate as a spike delegating `moq-mux`'s MoQ-independent FLV container engine (`rs/moq-mux/src/container/flv`, ~7.8k LoC, plus any shared FLV framing in `moq-rtmp`) to `kodecs-flv` from `moq-dev/kodecs` while keeping MoQ broadcast adapters and public API intact. After implementation, evaluate workspace LoC reduction, compile time, and `moq-mux` / `moq-rtmp` test and benchmark parity to decide whether adopting `kodecs-flv` is a clear net improvement before landing.

Non-goals: breaking `moq-mux` or `moq-rtmp` public API or wire format; re-exporting `kodecs-flv` types publicly; landing without a post-implementation improvement verdict.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure container engines (`mp4`/`fmp4`, `mkv`, `flv`) and pure codec parsers upstream into `moq-dev/kodecs`, and run each adoption in `moq` as a spike evaluated after implementation before landing (rejected: containers only; umbrella issue; landing without evaluation).

### Spike scope & evaluation

1. Audit any `moq-mux/src/container/flv` fixes landed after `kodecs-flv`'s extraction point and ensure they are ported upstream first.
2. Add `kodecs-flv` to workspace `Cargo.toml`, `rs/moq-mux/Cargo.toml`, and `rs/moq-rtmp/Cargo.toml` where shared, rewire `container/flv` onto it (keeping `kodecs-flv` strictly internal behind `moq-mux`-owned error/config types), and delete the extracted pure-FLV framing code and pure-FLV unit tests that moved to `kodecs`.
3. **Post-implementation evaluation (keep/drop verdict)**: compare before/after `moq-mux` + `moq-rtmp` LoC, incremental build times, FLV/RTMP integration tests, and `containers`/`export` benches. Land only if the swap is a clear net improvement.

Public API: none (`kodecs-flv` stays internal to `moq-mux` and `moq-rtmp`). Wire: none.

## Waiting

- moq-dev/kodecs: [kodecs-flv extraction](https://github.com/moq-dev/kodecs/issues/542) ships a published `kodecs-flv` crate on crates.io

## Related

- [Spike: fold thin MoQ media core from moq-mux into hang](/quest/0.23/hang-media-core.md) - separates thin MoQ media core from byte-stream containers
- [Adopt kodecs-mpegts in moq-mux](/quest/0.24/kodecs-mpegts.md) - precedent sans-IO container adoption pattern
