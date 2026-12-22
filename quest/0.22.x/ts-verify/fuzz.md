# [M] Fuzz MoQ MPEG-TS catalog, passthrough, MPTS, and export surfaces

## Goal

Nightly's `cargo-fuzz` matrix fuzzes `moq-mux`'s MoQ-layer MPEG-TS adapter surface (`Import` with `Catalog<ts::Ext>` including SI tracks, `pesPacket`, `verbatim`/SCTE-35, and `mux_rate`; `Passthrough`; `Programs` MPTS broadcast wiring; `Republish`; and `Export`/`Release` against untrusted `Catalog<ts::Ext>` and hostile MoQ frames) under linear memory/allocation caps, with real broadcast captures in the seed corpus and regressions replayed in `just check`.

Non-goals: pure-TS wire/PSI/SI/PES/step/schedule fuzzing inside `kodecs-mpegts` (migrated to [moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220)).

## Plan

Amended 2026-12-07 (maintainer, `/quest-plan` on `kodecs-mpegts`): ✅ migrated pure-TS parser/scheduler fuzzing to [moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220), keeping `moq-mux`'s `Catalog<ts::Ext>`, `Passthrough`, `Programs`, `Republish`, `Export`, and `Release` MoQ-surface fuzzing here.

Today `fuzz::ts` (`rs/moq-mux/src/fuzz.rs`) runs with `Catalog<()>` (`supports_mpegts = false`), leaving the MoQ `ts::Ext` catalog, `passthrough.rs`, `programs.rs`, `republish.rs`, `export.rs`, and `release.rs` adapter paths unfuzzed.
moq-srt's `srt` target (`rs/moq-srt/src/fuzz.rs`) reaches `Passthrough`, `Republish`, and `Programs` through its publisher, asserting only that a broadcast is announced after its catalog and moq-mux's heap bound: this quest adds the `ts::Ext`, packet, and export invariants. The fuzz matrix lives in `.github/workflows/suite-weekly.yml`.

Implementation guidance:
- Upgrade `fuzz::ts` to use `Catalog<ts::Ext>` (or add `ts_ext`, `ts_passthrough`, `ts_programs`, and `ts_export` targets in `fuzz/fuzz_targets/moq-mux/` and `fuzz/Cargo.toml`).
- Assert invariants on accepted outputs (bounded memory/allocations via `Counting`, valid 188-byte packet alignment and sync bytes on export/release, no panics on malformed `Catalog<ts::Ext>` / overlapping PIDs / pathological `muxRate` / oversized descriptors).
- Seed the corpus with `kyrion_dirtystart.ts`, `kyrion_mpeg2av_ac3.ts`, SCTE-35, SI/EIT, MPTS, Opus, AC-3, and fragmented PES fixtures.
- Register new targets in `.github/workflows/nightly.yml` and ensure `fuzz::tests::regressions` replays committed findings in `just check`.

Public API: none. Wire: none.

## Required

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - pure-TS parser/scheduler fuzzing moves to `moq-dev/kodecs#220`

## Related

- [Gateway and format parsers have fuzz targets](https://github.com/moq-dev/moq/pull/12316) - sibling fuzzing work for gateways and catalog formats
- [OSS-Fuzz](/quest/0.24/oss-fuzz.md) - runs these targets continuously once wired
