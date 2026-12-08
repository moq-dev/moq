# [XS] Emit an empty stco box in synthesized fMP4 init segments

## Goal

Synthesized fMP4 init segments emit an empty `stco` box inside every `stbl` per ISO/IEC 14496-12 so strict readers such as GPAC's MP4Box accept them.

Non-goals: changing non-fragmented MP4 `co64` output.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10853](https://github.com/moq-dev/moq/issues/10853).

Root cause verified on `main`: `rs/moq-mux/src/container/fmp4/mod.rs:1442-1447` (`build_mdia`) constructs `mp4_atom::Stbl { stsd: ..., ..Default::default() }`, leaving both `stco` and `co64` as `None`. ISO/IEC 14496-12 requires an empty `stco` (or `co64`) in every `stbl`, including fragmented init segments.

Steps:
- Set `stco: Some(mp4_atom::Stco::default())` in `build_mdia` (and check any other synthesized `Stbl` sites such as `wvtt`/`stpp` text tracks once [text export](/quest/0.23.0/text-export.md) re-lands).
- Add a unit test asserting that synthesized fMP4 init segments for video and audio tracks include `stco` (and check whether any existing byte-snapshot tests need updating).

Public API: none. Wire: none.

## Closes

- [#10853](https://github.com/moq-dev/moq/issues/10853)
