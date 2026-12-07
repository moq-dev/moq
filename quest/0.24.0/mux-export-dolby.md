# [S] Support AC-3 and E-AC-3 muxing in MP4, fMP4, and Matroska exports

## Goal

`moq-mux`'s fMP4/MP4 and Matroska exporters write valid AC-3 (`ac-3` / `dac3`, `A_AC3`) and E-AC-3 (`ec-3` / `dec3`, `A_EAC3`) tracks so broadcasts carrying ATSC or DVB Dolby audio export with their Dolby tracks intact. Non-goals: Dolby decoding or default-selection skipping of unsupported codecs (covered in `0.22.x-later`).

## Plan

Split from [moq-dev/moq#10918](https://github.com/moq-dev/moq/issues/10918) (decided 2026-12-06, maintainer, `/quest-import`: ✅ do both, skipping unsupported codecs on default selection in `0.22.x-later` and adding native AC-3/E-AC-3 muxing here in `0.24.0`).

- Add ISO BMFF `ac-3` (`dac3`) and `ec-3` (`dec3`) sample entries in `rs/moq-mux/src/container/fmp4/` (synthesizing `dac3`/`dec3` from the first syncframe when the catalog description is absent, as with Annex-B video).
- Add Matroska `A_AC3` and `A_EAC3` track entries in `rs/moq-mux/src/container/mkv/export.rs`.
- Verify exported MP4, fMP4, and Matroska streams with unit tests and `ffprobe` / round-trip checks.

Public API: none. Wire: none.

## Related

- [MP4 and Matroska default exports skip unsupported codecs](/quest/0.22.x-later/mux-export-skip-unsupported-default.md) - default-selection safety net for unsupported codecs (`#10918`)
