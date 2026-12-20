# [S] The WebRTC GoogCC port has every upstream fix it needs

## Goal

kongest's `gcc` module (GoogCC) carries every fix WebRTC has landed in
its source files since the last check, each ported with its test or recorded
as not applying, and its module doc names the newest WebRTC revision checked.

## Plan

Recurring child of the [vendor sync](/quest/0.24/vendor-sync/README.md), which
says how each run works and recurs.

Last checked 2026-12-14 ([moq-dev/moq#11790](https://github.com/moq-dev/moq/pull/11790)):
`rs/kongest/src/gcc/mod.rs` records WebRTC
[`992bc4b5de`](https://webrtc.googlesource.com/src/+/992bc4b5de), along with
the [Chrome security notices](https://chromereleases.googleblog.com/). Clone
`https://webrtc.googlesource.com/src` (its Gitiles history pages need a Google
sign-in) and diff `modules/congestion_controller/goog_cc`, `api/transport`,
`api/units`, `modules/pacing` and `modules/remote_bitrate_estimator` from that
revision, applying the changes file by file. Keep the recorded departures (the
ALR detector's per-send rounding, the 1 Mbit/s start, restarted probe
clusters) unless upstream fixes what they work around.

Learned: QUIC changes the shape of most upstream fixes, so check what the
port already holds first. `received_with_send_info` excludes ambiguous times
before delay, probe and RTT estimation; QUIC never reuses packet numbers, so
same-SSRC retransmission fixes already hold, and the port never erases a
recorded loss on receipt. A path change rebuilds the controller, so route
notification changes do not apply. QUIC supplies ACKs directly, so receiver
feedback generation and its stats do not apply. Neither the RTP router, the
queued pacer, nor TURN is ported.

GoogCC is a candidate in the [realtime uplink bake-off](/quest/0.24/quic-realtime.md);
check whether the bake-off kept it first, and drop this child if it deleted
GoogCC. No WebRTC audio code remains to sync.

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run once per release cycle
