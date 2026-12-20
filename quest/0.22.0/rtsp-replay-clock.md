# [M] Align RTSP streams using explicit RTP-Info PLAY origins

## Goal

Preserve relative capture times whenever streams share a PLAY origin, including
replays, exact starts and partial RTP-Info. Keep streams without a shared
origin independent. Preserve the replay and fixed-clock guarantees tested in
`rs/moq-rtsp/src/client/test/replay_clock.rs`.

## Plan

The [maintainer decision](https://github.com/moq-dev/moq/pull/11740#issuecomment-7718002887)
defers all PLAY alignment until [Retina exposes per-stream origins](https://github.com/scottlamb/retina/issues/175).
Keep ignoring RTP-Info until then.

The retroactive review of [moq-dev/moq#9633](https://github.com/moq-dev/moq/pull/9633)
found the original timing regressions. Retina 0.4.22's `Permissive` policy uses RTP-Info
only when every selected stream has it. It exposes neither individual advertised origins
nor whether each start came from PLAY or the first packet. A zero first elapsed timestamp
can mean either, and a first decoded frame can follow packets that never emitted a frame.

Use explicit per-stream PLAY origins. Map stream zeros
to presentation time or sender time, use a stream with both to connect the two domains,
then place each connected group once using the tightest arrival bound. Test a replay without reports, a single-report bridge, a zero-offset
start with unequal encoder delays, a three-stream bridge and an unlinked mixed session
with the scripted RTSP server.

## Waiting

- scottlamb/retina: verify a published release exposes each advertised PLAY rtptime or the raw PLAY response, tracked in [Retina issue 175](https://github.com/scottlamb/retina/issues/175).
