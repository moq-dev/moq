# [S] Recheck Pipecat 0.22.x barge-in and paired calls after the playback fix

## Goal

The paired `moq/0.22` branches on `kixelated/pipecat` and
`kixelated/pipecat-client-web-transports` pass a real-wire headless Chromium
(Playwright) E2E validation covering serve mode, `moq-relay` `0.22.x` mode,
WebSocket fallback, bidirectional Opus audio, barge-in interruption,
cold-start retry, reconnect recovery, and clean teardown. Fix Pipecat bugs
on the owning fork and report library bugs to `moq-dev/moq`. Record the
evidence for
[upstream-landing.md](/quest/0.22.0/release/pipecat/upstream-landing.md).

Delete this quest once the paired E2E suite passes cleanly on the pushed
`kixelated/*` heads.

## Plan

The [first paired run](/quest/0.22.0/release/pipecat/upstream-landing.md)
failed only barge-in. The playback fix belongs to
[moq-dev/moq#15225](https://github.com/moq-dev/moq/issues/15225). With
`main` in its breaking phase, the fix needs to land there first, then
[port to `release`](/RELEASE.md#releases) separately for the next
[patch cut](/quest/0.22.0/release/cut.md).

After publication, update the browser fork's lock to the fixed published
`@moq/watch` 0.22.x and repeat the suite against both pushed `moq/0.22`
heads. Keep track rotation and other workarounds out of the forks.

1. **Paired Playwright E2E run (headless Chromium, modeled on
   `moq-dev/demos/voice/smoke.ts`):**
   - Run Chromium with `--use-fake-device-for-media-stream` and
     `--use-fake-ui-for-media-stream`, loading the built
     `@pipecat-ai/moq-transport` bundle against a real deterministic Python
     `MOQTransport` bot (synthetic tone/echo processor, no external LLM/TTS
     API keys required).
   - Exercise **both topologies**:
     1. **Serve mode (`python bot.py -t moq`):** hit `POST /start`, feed the
        returned `{ moq: { relayUrl, certHash, ... } }` directly into
        `MoqTransport`, and verify WebTransport connects using the pinned
        self-signed certificate hash.
     2. **Relay mode:** run a real `moq-relay` `0.22.x` with both anonymous
        and JWT-authenticated paths, plus a WebSocket-fallback pass
        (UDP/WebTransport blocked).
   - Assert every end-to-end invariant:
     - `client-ready` → `bot-ready` RTVI handshake completes (proves `Timed`
       unwrapping and track-level `deflate` interop both ways).
     - Browser mic Opus audio reaches the bot's `on_audio_received` with
       non-empty PCM. The faster-than-real-time TTS burst decodes in
       `Watch.Audio.Decoder` at the expected sample rate (no pitch shift).
     - Barge-in (`user-started-speaking` → `_resetBotAudio()` + bot
       `cut_audio()`) flushes buffered lookahead audio cleanly. Send a
       two-second 600 Hz burst at 24 kHz, interrupt once the tone plays and
       most of it is buffered (1.96 s in the failing run), then sample PCM
       at `Watch.Audio.Decoder.out.root`. Require silence from 250 ms
       after `user-started-speaking` until requesting a 1200 Hz reply at
       500 ms. Allow the reply its first-turn latency plus one PCM block
       from the bot's RTVI acknowledgement to audible onset. The first
       tone took 139–238 ms on loopback and a 2048-sample block took
       46 ms at 44.1 kHz. The silence check gives the cut a full measured
       startup interval and still catches a partially drained tail.
     - Cold-start / relay-down retry: start the browser **before** the bot or
       relay is listening and verify initial-dial retries connect once it
       comes up within `relayRetryTimeoutMs`.
     - Relay restart mid-call recovers the session and deduplicates replayed
       RTVI transcript records.
     - Disconnect from either side (`session-ending`) completes cleanly with
       zero Chromium renderer crashes and zero Python unretrieved-task
       warnings.

2. **Record evidence:**
   - Push any fixes found during E2E to the `kixelated/pipecat` and
     `kixelated/pipecat-client-web-transports` `moq/0.22` branches and
     record the verified head SHAs and test results in
     [upstream-landing.md](/quest/0.22.0/release/pipecat/upstream-landing.md)
     so upstream PR descriptions can cite them directly.

Public API: none. Wire: none (in `moq-dev/moq`).

## Waiting

- moq-dev/moq: publish the buffered audio reset fix on npm for 0.22.x. Check
  `npm view @moq/watch@0.22 version` and verify the published package
  stops the queued tone in the issue's standalone `Player.reset()` case.

## Required

- [Port @moq/watch audio reset drain to release](/quest/0.22.0/release/port-watch-audio-reset.md) - lands the release backport before npm publication and Pipecat re-validation

## Related

- [#15225](https://github.com/moq-dev/moq/issues/15225) - encoded audio survives a player reset
- [Land Pipecat 0.22.x upstream and bump pipecat-prebuilt](/quest/0.22.0/release/pipecat/upstream-landing.md) -
  consumes the verified fork heads and E2E evidence from this quest
