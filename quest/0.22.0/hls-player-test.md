# [M] HLS browser playback

## Goal

A nightly browser test plays a `moq-hls` broadcast with hls.js
and checks that the player reloads, switches renditions, and survives a
mid-run reconfiguration and a long GOP without stalling, with playback time
advancing at real time.

## Plan

From the 2026-10-24 moq-hls audit. Decided with the maintainer on 2026-10-24:
it follows segment conformance (`rs/moq-hls/tests/integration/conformance.rs`),
reusing its broadcast fixture, and stays nightly since a browser run is slow. Impair the
path with bufferbloat (a rate limit below the media bitrate behind a deep,
finite queue) to drive a down-switch. Updated 2026-12-10 (maintainer, `/quest-plan`
feature audit): dropped `dash.js` because DASH MPD export is being deleted in
[delete-hls-dash](/quest/0.23/delete-hls-dash.md).

Public API: none. Wire: none.
