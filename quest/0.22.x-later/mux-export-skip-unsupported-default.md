# [S] MP4 and Matroska default exports skip unsupported audio codecs

## Goal

Default `moq export` to MP4, fMP4, and Matroska skips renditions whose codec the target container cannot carry (such as ATSC Dolby already shipped in `ts::Import` and DVB Dolby added in `#10883`, when present alongside supported AAC) instead of failing on header write, while refusing an explicit pick of an unsupported codec or a broadcast with no usable rendition. Non-goals: adding native AC-3/E-AC-3 muxing (tracked separately in `0.24.0`).

## Plan

Found in review of [moq-dev/moq#10883](https://github.com/moq-dev/moq/pull/10883) (DVB Dolby `0x06` with descriptor `0x6A`/`0x7A`); this already affects shipped ATSC AC-3 (`0x81`) and E-AC-3 (`0x87`) imports (`rs/moq-mux/src/container/ts/import.rs:45`, failing at `fmp4/mod.rs:1290` and `mkv/export.rs:1135`).

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10918](https://github.com/moq-dev/moq/issues/10918)): ✅ do both: skip unsupported codecs on default selection here in `0.22.x-later` as a general safety net for every unsupported codec, and add native AC-3/E-AC-3 muxing in [MP4 and Matroska Dolby export](/quest/0.24.0/mux-export-dolby.md) (rejected: only skipping unsupported codecs; only adding Dolby muxing without protecting default selection).

- Filter default rendition selection for `mp4`, `fmp4`, and `mkv` exports so unsupported codecs are skipped when other usable renditions exist, while an explicit `--audio-name` pick of an unsupported codec or a broadcast with zero exportable renditions still fails loudly.
- Add tests covering a multi-audio broadcast (H.264 + AAC + AC-3) under default selection, explicit refusal via `--audio-name <dolby-rendition>` (note: `AudioCodecArg` in `rs/moq-cli/src/subscribe.rs:71-75` only accepts `aac`, `opus`, and `pcm`, so `--audio-codec ac-3` would fail during argument parsing rather than exercising export selection), and a Dolby-only broadcast failing cleanly.

Public API: none. Wire: none.

## Closes

- [#10918](https://github.com/moq-dev/moq/issues/10918)

## Related

- [MP4 and Matroska Dolby export](/quest/0.24.0/mux-export-dolby.md) - native AC-3 and E-AC-3 muxing for the next cycle
