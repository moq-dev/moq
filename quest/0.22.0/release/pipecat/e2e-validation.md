# [S] Validate paired Pipecat 0.22.x end-to-end in headless Chromium

## Goal

The paired `moq/0.22` branches on `kixelated/pipecat` and
`kixelated/pipecat-client-web-transports` pass a real-wire headless Chromium
(Playwright) E2E validation covering serve mode, `moq-relay` `0.22.x` mode,
WebSocket fallback, bidirectional Opus audio, barge-in interruption,
cold-start retry, reconnect recovery, and clean teardown, with any findings
fixed on those fork branches and the evidence recorded for
[upstream-landing.md](/quest/0.22.0/release/pipecat/upstream-landing.md).

Delete this quest once the paired E2E suite passes cleanly on the pushed
`kixelated/*` heads.

## Plan

Because both Pipecat repos' existing unit suites mock out `moq-rs` and
`@moq/*`, real-wire browser ↔ Python validation must pass before opening
upstream PRs.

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
       non-empty PCM; bot's faster-than-real-time TTS burst decodes in
       `Watch.Audio.Decoder` at the expected sample rate (no pitch shift).
     - Barge-in (`user-started-speaking` → `_resetBotAudio()` + bot
       `cut_audio()`) flushes buffered lookahead audio cleanly.
     - Cold-start / relay-down retry: start the browser **before** the bot or
       relay is listening and verify initial-dial retries connect once it
       comes up within `relayRetryTimeoutMs`.
     - Relay restart mid-call recovers the session and deduplicates replayed
       RTVI transcript records.
     - Disconnect from either side (`session-ending`) completes cleanly with
       zero Chromium renderer crashes and zero Python unretrieved-task
       warnings.

2. **Informational relay check:**
   - Check what protocol version target relays (e.g. `cdn.moq.dev`) negotiate
     so PR notes accurately report whether wire compression (`moq-lite-07`)
     is active or plain-frame fallback applies on older relays.

3. **Record evidence:**
   - Push any fixes found during E2E to the `kixelated/pipecat` and
     `kixelated/pipecat-client-web-transports` `moq/0.22` branches and
     record the verified head SHAs and test results in
     [upstream-landing.md](/quest/0.22.0/release/pipecat/upstream-landing.md)
     so upstream PR descriptions can cite them directly.

Public API: none. Wire: none (in `moq-dev/moq`).

## Required

- [Port Pipecat Python MOQTransport to moq-rs 0.22.x](/quest/0.22.0/release/pipecat/python-port.md) -
  provides the tested `kixelated/pipecat` `moq/0.22` branch
- [Port @pipecat-ai/moq-transport to @moq/* 0.22.x](/quest/0.22.0/release/pipecat/js-port.md) -
  provides the tested `kixelated/pipecat-client-web-transports` `moq/0.22`
  branch

## Related

- [Land Pipecat 0.22.x upstream and bump pipecat-prebuilt](/quest/0.22.0/release/pipecat/upstream-landing.md) -
  consumes the verified fork heads and E2E evidence from this quest
