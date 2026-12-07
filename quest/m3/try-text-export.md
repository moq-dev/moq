# [XS] Try and promote text export (WebVTT/SubRip and HLS/DASH subtitles)

## Goal

The maintainer tries `moq export vtt`, `moq export subrip`, and HLS/DASH WebVTT subtitles once [text export](/quest/m3/transcribe/export.md) lands, and promotes the feature if it holds up.

Non-goals: implementing new export formats.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10854](https://github.com/moq-dev/moq/issues/10854) (user-facing launch follow-up for [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828)).

Try `moq ... export --text-name <name> vtt > captions.vtt`, `subrip`, and a player on `moq export hls` / DASH with a captioned or transcribed broadcast, then promote if it holds up. Delete this quest once done.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): try `moq export vtt` / `subrip` and HLS/DASH subtitles once [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828) lands, and promote the feature if it holds up. Verify by checking off the maintainer's confirmation here and deleting this quest.

## Required

- [Export text renditions as WebVTT and SRT](/quest/m3/transcribe/export.md) - ships the text exporters ([moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828))

## Closes

- [#10854](https://github.com/moq-dev/moq/issues/10854)
