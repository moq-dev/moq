# [M] Keep WHEP audio within 125 ms behind video in Chromium

## Goal

WHEP playback from `moq export webrtc` in Chromium keeps sound within 125 ms behind the picture (the ITU-R BT.1359-1 noticeability threshold for late audio), enforced by `just test transcode rtmp-whep` (`test/interop/clients/js/whep-sync.ts`).

Non-goals: `@moq/watch` A/V sync, other browsers, a general WebRTC pacing rewrite, or masking the offset by artificially delaying video.

## Plan

Decided 2026-12-22 (afk, `/quest-afk` on `/quest-import` of [moq-dev/moq#13137](https://github.com/moq-dev/moq/issues/13137)): ✅ plan as a diagnose-then-fix quest blocked on [moq-dev/moq#13123](https://github.com/moq-dev/moq/pull/13123) merging its `whep-sync.ts` harness (rejected: leaving `#13137` open unscheduled until someone diagnoses the root cause offline).

**Verified baseline and current state:**

- In `just test transcode rtmp-whep` (added by [moq-dev/moq#13123](https://github.com/moq-dev/moq/pull/13123)), Chromium plays sound roughly 105 to 180 ms behind the picture (and up to ~300 ms during the opening seconds), with or without `moq transcode` in the path. A plain Chromium-to-Chromium `RTCPeerConnection` loopback measured 19 ms under the same check, ruling out the measurement harness, and sharing one SDP `msid` did not change the offset.
- Chromium `getStats()` reported an audio jitter buffer around 75 to 99 ms versus 1 to 2 ms for video.
- On `main`, audio and video egress already share one `EgressClock` (`rs/moq-webrtc/src/egress.rs:62-100`), used in `Session::write` (`rs/moq-webrtc/src/session.rs:311-313`) and covered by `egress_clock_ignores_cross_track_dequeue_jitter` (`rs/moq-webrtc/src/egress/tests.rs:748`).
- `str0m` (`0.26.0` in `Cargo.lock`) defaults RTCP Sender Report intervals (`RtcpReportIntervals`) to 5 s for audio and 1 s for video.
- The root cause is still unknown; the leading hypothesis is bursty audio packet arrival inflating Chromium's audio jitter buffer (75 to 99 ms vs 1 to 2 ms video), or sender-report cadence/wallclock alignment.

**Approach (diagnose then fix):**

1. **Measure both ends**: record per-track send wallclock, RTP timestamps, inter-packet spacing, and outgoing RTCP Sender Reports in `moq-webrtc` alongside Chromium's `getStats()` (`jitterBufferDelay`, `jitterBufferEmittedCount`, `jitter`, and remote SR timestamps) during `just test transcode rtmp-whep`.
2. **Isolate burstiness vs transport/SR**: compare smooth native Opus input against RTMP/TS-ingested input (with and without transcoding) to determine whether audio frame bursts from ingest/transcode/egress inflate Chromium's audio jitter buffer, or whether RTP/RTCP timing in `moq-webrtc` or `str0m` drives the skew.
3. **Fix the identified layer**: apply the fix in whichever layer the data names (do not paper over it by delaying video). Note that if diagnosis points into `str0m` (for example SR cadence or RTP send timing), the fix may need to land upstream in `str0m` and be brought in via a dependency update.
4. **Enforce and cover**: tighten `LATE` in `test/interop/clients/js/whep-sync.ts` from `185` ms to `125` ms so `just test transcode rtmp-whep` gates the BT.1359-1 noticeability threshold, and add a deterministic unit or integration test reproducing the root cause found.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13123](https://github.com/moq-dev/moq/pull/13123) merges so `just test transcode rtmp-whep` and `test/interop/clients/js/whep-sync.ts` exist on `main` (check `gh pr view 13123 -R moq-dev/moq --json state,mergedAt`).

## Closes

- [#13137](https://github.com/moq-dev/moq/issues/13137)
