# [S] WebRTC egress follows a replaced sibling broadcast

## Goal

A `moq-webrtc` egress rendition that reads a sibling broadcast (the catalog's `broadcast` field)
keeps playing when that sibling's publisher is replaced, even if the catalog itself doesn't change.

## Plan

Found while iterating [moq-dev/moq#9807](https://github.com/moq-dev/moq/pull/9807); the behavior
predates it. `rs/moq-webrtc/src/egress.rs` resolves a rendition's `Target` once and re-picks only on
catalog changes, so a sibling broadcast that goes away and comes back under a new publisher leaves
the rendition on the dead subscription.

Re-resolving does not help: `Source::resolve` returns the pinned publisher for good
(`rs/moq-mux/src/source.rs`), the egress re-pick compares only path and track, and an overlapping
takeover can keep the path announced throughout. Drive the sibling rendition from `Source::follow`
instead, subscribing on each identity it yields and restarting when one ends, so the change is
learned through MoQ rather than a timer.

A replacement publisher starts its own timeline, far below a long-running publisher's, and
`Pump::joins` only switches at a frame past the playhead (`egress.rs`), so playback would stall.
At a handover to a different publisher, map the new subscription's timestamps onto the line's RTP
timeline (offset = playhead + one frame - first keyframe timestamp) instead of requiring a
timestamp past the playhead (found re-reviewing
[moq-dev/moq#9850](https://github.com/moq-dev/moq/pull/9850)). Timestamps belong to the
broadcast's timeline, so compute that offset once per replacement broadcast from the first line
to hand over and apply it to every line following that broadcast, keeping the audio and video
separation the new publisher gave them. Decided 2026-11-29 (maintainer, /quest-run): choose that shared offset against every
affected line's cutover playhead: the largest playhead plus one frame, less each line's first
replacement timestamp, taken over the lines, so each line's first replacement frame advances it
while the A/V separation holds. Test audio switching first while the old video line has already
played past where its first replacement keyframe would land.

Tests, beside the existing "moved to a sibling broadcast" case and with the catalog unchanged: an
overlapping takeover, a disappear-then-return, a replacement whose first keyframe starts below
the old playhead, and an audio and video replacement whose first frames are 200 ms apart and stay
200 ms apart after the handover.

Public API: none. Wire: none.
