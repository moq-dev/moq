# [L] Spike: adopt kodecs-mp4 in moq-mux

## Goal

Implement and evaluate as a spike delegating `moq-mux`'s MoQ-independent fMP4/CMAF, MP4, and ISOBMFF container engine (`rs/moq-mux/src/container/{fmp4,mp4,isobmff}`, ~29.8k LoC) to `kodecs-mp4` from `moq-dev/kodecs` while keeping MoQ broadcast adapters (`Import`, `Export`, `Muxer` shells and catalog bridging) and public API intact. After implementation, evaluate workspace LoC reduction, compile time, test/fuzz parity, and benchmark results (`containers`, `export`) to decide whether adopting `kodecs-mp4` is a clear net improvement before landing.

Non-goals: breaking `moq-mux`'s public API or wire format; re-exporting `kodecs-mp4` types publicly; landing without a post-implementation improvement verdict.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ extract pure container engines (`mp4`/`fmp4`, `mkv`, `flv`) and pure codec parsers upstream into `moq-dev/kodecs` (joining `kodecs-mpegts`), and run each adoption in `moq` as a spike evaluated after implementation before landing (rejected: containers only; umbrella issue; landing without evaluation).

### Spike scope & evaluation

1. Audit any `moq-mux/src/container/{fmp4,mp4,isobmff}` fixes landed after `kodecs-mp4`'s extraction point and ensure they are ported upstream first so no fix is dropped.
2. Add `kodecs-mp4` to workspace `Cargo.toml` and `rs/moq-mux/Cargo.toml`, rewire `container/{fmp4,mp4,isobmff}` onto it (keeping `kodecs-mp4` strictly internal behind `moq-mux`-owned error/config types), and delete the extracted pure-ISOBMFF code and pure-MP4 unit tests that moved to `kodecs`.
3. **Post-implementation evaluation (keep/drop verdict)**: compare before/after `moq-mux` LoC, `mp4-atom` dependency surface, incremental build times, `moq-mux` / `moq-hls` / `moq-cli` integration suites, and `just bench` (`containers`, `export`). Land only if the swap is a clear net improvement.

Public API: none (`kodecs-mp4` stays internal to `moq-mux`). Wire: none.

## Waiting

- moq-dev/kodecs: [kodecs-mp4 extraction](https://github.com/moq-dev/kodecs/issues/540) ships a published `kodecs-mp4` crate on crates.io covering `fmp4`, `mp4`, and `isobmff`

## Related

- [Spike: fold thin MoQ media core from moq-mux into hang](/quest/0.23/hang-media-core.md) - separates thin MoQ media core from byte-stream containers
- [Adopt kodecs-mpegts in moq-mux](/quest/0.24/kodecs-mpegts.md) - precedent sans-IO container adoption pattern
