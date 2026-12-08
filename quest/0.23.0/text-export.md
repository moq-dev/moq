# [M] Re-land WebVTT and SubRip text export

## Goal

The exporters write every text-native rendition (`vtt`, `ttml`, `utf8`,
`transcript`) as the text the container carries: an HLS subtitles rendition and
a DASH text adaptation set of WebVTT segments beside the media, a `wvtt` track
in fMP4 (every format but `ttml`, which waits for [stpp](/quest/m3/transcribe/export.md)), and `S_TEXT/WEBVTT` or `S_TEXT/UTF8` (SRT) in Matroska. `moq export vtt` and
`moq export subrip` write one text rendition as a sidecar file, as `moq export
h264` does for a video one; SubRip takes its full name because `moq export
srt` is already the SRT transport. A transcript exports only its final segments;
interim revisions never reach an export.

## Plan

Landed 2026-12-07 as [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828)
(squash commit `16bb969b6f`) and reverted whole to keep the 0.22 additive
phase: `just api-diff --deny` reads two `moq-hls` changes as breaks against
0.22.0, `export::rendition::Kind` gaining `Text` and `master::render` taking a
third `subtitles` argument. Its `moq-mux` and CLI additions went with it,
since they only feed those exporters.

Re-land once the API phase opens by reverting the revert's `rs/` and `doc/`
changes only, then merging `main`. Its quest edits stay: the follow-ups that
now require this quest drop that link instead of returning to
[stpp](/quest/m3/transcribe/export.md), which waits on mp4-atom. That PR's body holds the design and every decision it settled (cue
conversion in `moq_mux::container::text::Decoder`, the `wvtt` and `S_TEXT`
writers, HLS `GROUP-ID="subs"` renditions and DASH `text/vtt` segments, and
which edge cases were deferred). It is breaking, so the PR title takes `!`
and its Impact section carries the migration: handle `Kind::Text` in
exhaustive matches, and pass `&[]` as `master::render`'s `subtitles` to keep
the old output. Rewrite [stpp](/quest/m3/transcribe/export.md)'s "today"
line if anything it names changed. The re-land also brings back that PR's
fix for a Matroska export switched to a zero cluster duration with a cluster
open, which on 0.22.x holds the open cluster until the next frame.

Public API: breaking in `moq-hls`, additive in `moq-mux` and the CLI. Wire:
none.

## Waiting

- Maintainer (action): open the API or wire phase before this re-lands. Check: `version.json`'s
  `"phase"` is `"api"` or `"wire"`.

## Related

- [moq-dev/moq#10965](https://github.com/moq-dev/moq/issues/10965) - edge cases deferred from that PR's review, which apply again once this re-lands
