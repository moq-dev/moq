# [S] Serve LL-HLS playlist delta updates

## Goal

Every live `moq-hls` media playlist advertises `CAN-SKIP-UNTIL`, and a
request with `_HLS_skip=YES` or `_HLS_skip=v2` gets a delta update that
replaces the segments older than that boundary with `EXT-X-SKIP`, which
Safari and hls.js in `lowLatencyMode` merge into their playlist.

## Plan

See [the epic's decisions](/quest/0.22.x-later/ll-hls/README.md#plan): always
advertise delta updates, ignoring RFC 8216bis's minimum of six target
durations. Set `CAN-SKIP-UNTIL` to the span that lists parts (three target
durations), so a delta update keeps every part tag and skips only whole
segments. Apply `v2` like `YES` while the playlist carries no
`EXT-X-DATERANGE`. An ended playlist ignores `_HLS_skip` and answers in full.
Combine it with blocking reload: a held `_HLS_skip` request answers a delta,
and `_HLS_skip` is stripped from propagated child URLs alongside `_HLS_msn`
and `_HLS_part`.

Verify that Safari and hls.js play through repeated delta updates. If either
rejects a boundary under six target durations, stop and put the choice to
the maintainer under `## Waiting` with the observed failure.

Public API: none. Wire: none.

## Hosts

- macos - Safari playback

## Required

- [Serve LL-HLS playlists](/quest/0.22.x-later/ll-hls/playlist.md) - the playlists it shortens
