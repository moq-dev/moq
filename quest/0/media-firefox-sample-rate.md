# [M] Fix Media (firefox player) audio sample-rate change failure

## Goal

Nightly's `Media (firefox player)` release-check job passes `audio sample-rate change` reliably without the Firefox player stalling with a suspended `AudioContext` when the audio track switches sample rate.

## Plan

Evidence from Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) (`c75d6e17d4`, `Media (firefox player)`):

```
FAIL audio sample-rate change: the player never followed from audio:audio (opus 48000Hz x1):
{"seq":179,"broadcastActive":true,"broadcastStatus":"live","userActivated":true,"painted":true,
 "videoFrames":234,"hasAudio":false,"audioBytes":18792,"audioContext":"suspended",
 "audioTimestamp":113818.145833,"audioStalled":true,"audioBuffered":[[113708,113818]],
 "paused":false,"resources":{"transports":0,"sockets":1,"audioContexts":1,"workers":0}}
```

Note the runner was NOT CPU-starved (`+3.50s idle 82.5%: firefox 21.6%, chrome:renderer 15.7%, moq-relay 5.9%`).

Steps:
- Check recent Nightly runs for the first failing commit of `Media (firefox player)` (`audio sample-rate change`) and bisect if deterministic.
- Reproduce locally with `just test media --browsers firefox --media-cases sample-rate` (or the matching case name in `test/interop/media.sh`).
- Root-cause why `@moq/watch` (or Firefox's `AudioContext` teardown/recreation on sample-rate change) ends up with `hasAudio: false`, `audioContext: "suspended"`, `audioStalled: true`, fix the root cause (without loosening timeouts or retries), and add a focused regression test proving the failure before the fix and passing after.

Public API: none expected. Wire: none.

## Related

- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - tracks all release-check Nightly members staying green
