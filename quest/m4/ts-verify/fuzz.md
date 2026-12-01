# [M] Fuzz MPEG-TS ext catalog, passthrough, MPTS, and export

## Goal

Nightly's `cargo-fuzz` matrix fuzzes the full MPEG-TS parser and serializer surface (`Import` with `Catalog<ts::Ext>` including SI, `pesPacket`, `verbatim`/SCTE-35, and `mux_rate`; `Passthrough`; `Programs` MPTS; `Republish`/`Step`; and `Export`/`Release` against untrusted `Catalog<ts::Ext>` and hostile frames) under linear memory/allocation caps, with real broadcast captures in the seed corpus and regressions replayed in `just check`.

## Plan

Today `rs/moq-mux/src/fuzz.rs:97-127` runs `fuzz::ts` with `Catalog<()>` (`supports_mpegts = false`), leaving ~70% of the TS codebase (all of `si.rs`, `pesPacket`, `verbatim`/SCTE-35 CRC rewriting, `mux_rate.rs`, `passthrough.rs`, `programs.rs`, `step.rs`, `export.rs`, and `release.rs`) completely unfuzzed.

Implementation guidance:
- Upgrade `fuzz::ts` to use `Catalog<ts::Ext>` (or add `ts_ext`, `ts_passthrough`, `ts_programs`, and `ts_export` targets in `rs/moq-mux/fuzz/`).
- Assert invariants on accepted outputs (bounded memory/allocations via `Counting`, valid 188-byte packet alignment and sync bytes on export/release, no panics on malformed `Catalog<ts::Ext>` / overlapping PIDs / pathological `muxRate` / oversized descriptors).
- Seed the corpus with `kyrion_dirtystart.ts`, `kyrion_mpeg2av_ac3.ts`, SCTE-35, SI/EIT, MPTS, Opus, AC-3, and fragmented PES fixtures.
- Register new targets in `.github/workflows/nightly.yml` and ensure `fuzz::tests::regressions` replays committed findings in `just check`.

Public API: none. Wire: none.

## Related

- [Gateway and format parsers have fuzz targets](/quest/m4/fuzz-gateway-parsers.md) - sibling fuzzing work for gateways and catalog formats
- [OSS-Fuzz](/quest/m4/oss-fuzz.md) - runs these targets continuously once wired
