# [XS] Try and promote text export (WebVTT/SubRip and HLS subtitles)

## Goal

The maintainer tries `moq export vtt`, `moq export subrip`, and HLS WebVTT subtitles once [text export](/quest/0.23/text-export.md) re-lands, and promotes the feature if it holds up.

Non-goals: implementing new export formats.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10854](https://github.com/moq-dev/moq/issues/10854) (user-facing launch follow-up for [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828)). Updated 2026-12-10: dropped DASH subtitles per [delete-hls-dash](/quest/0.23/delete-hls-dash.md).

Try `moq ... export --text-name <name> vtt > captions.vtt`, `subrip`, and a player on `moq export hls` with a captioned or transcribed broadcast, then promote if it holds up. Delete this quest once done.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): try `moq export vtt` / `subrip` and HLS subtitles once [text export](/quest/0.23/text-export.md) re-lands ([moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828) was reverted to keep 0.22 additive), and promote the feature if it holds up. Verify by checking off the maintainer's confirmation here and deleting this quest.

## Required

- [Re-land WebVTT and SubRip text export](/quest/0.23/text-export.md) - ships the text exporters ([moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828))

## Closes

- [#10854](https://github.com/moq-dev/moq/issues/10854)
