# [S] Record text renditions in moq export hls --output and offer included subtitles

## Goal

`moq export hls --output` (`rs/moq-cli/src/hls/record.rs`) records text renditions as WebVTT subtitle segments, root `include` entries in `moq-hls` offer included broadcasts' subtitles, and text-only broadcasts emit silent spans accurately.

Non-goals: non-WebVTT HLS subtitle formats.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10852](https://github.com/moq-dev/moq/issues/10852) (follow-up to [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828)).

Verified on `main`: `rs/moq-cli/src/hls/record.rs` assumes CMAF segments with an init and only handles `Kind::Video` and `Kind::Audio`; `moq-hls` `include` entries list only audio and video; and text-only broadcasts lack another rendition's segments to advance silent spans.

Steps:
- Extend `rs/moq-cli/src/hls/record.rs` to write WebVTT subtitle segments and playlist entries (without requiring a CMAF init segment) for text renditions.
- Expose included broadcasts' text renditions in `moq-hls` master playlists for root `include` entries.
- Advance silent spans for broadcasts that carry only text renditions, and cover all three behaviors with unit tests.

Public API: none. Wire: none.

## Required

- [Export text renditions as WebVTT and SRT](/quest/m3/transcribe/export.md) - lands live HLS WebVTT subtitle export ([moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828))

## Closes

- [#10852](https://github.com/moq-dev/moq/issues/10852)
