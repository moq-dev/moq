# [S] Keep CMAF rendition failure tests independent of host timers

## Goal

The outgoing and pending rendition failure cases in
`js/watch/src/video/decoder.test.ts` verify decoder errors through a rendition
switch even when the host pauses between codec creation and observation.

## Plan

Local `just ci` on [the Dart retirement PR](https://github.com/moq-dev/moq/pull/11332)
failed in `clears an outgoing cmaf failure once the source changes before the
replacement plays` and `keeps a failed pending cmaf rendition out of the active
slot`. Both tripped the host clock guard on the playback stall timer in
`js/watch/src/video/decoder.ts`. The first also timed out waiting for
`playback.codecs === 2`. The PR changes neither the decoder nor its tests.

Reproduce by delaying observation in the fixture. Use the existing manual
clock for playback and await the mock codec's creation directly. Keep the
error and cleanup assertions and verify both CMAF and legacy cases.
