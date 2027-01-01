# [S] Land Pipecat 0.22.x upstream and bump pipecat-prebuilt

## Goal

The validated `0.22.x` ports from `kixelated/pipecat` and
`kixelated/pipecat-client-web-transports` are merged upstream into
`pipecat-ai/pipecat` and `pipecat-ai/pipecat-client-web-transports`, and
`pipecat-ai/pipecat-prebuilt` bumps `@pipecat-ai/moq-transport` and connects
cleanly against a `0.22.x` Pipecat bot.

Delete this quest once all three upstream PRs are merged and
`pipecat-prebuilt` is verified against the published `0.22.x` packages.

## Plan

**Blocked on barge-in.** The 2027-01-01 paired run tested these `moq/0.22`
heads over loopback in Playwright 1.66.1 with headless Chromium 159.0.8154.6.
The run used a temporary harness and bot, neither retained in the repo.

- [Python](https://github.com/kixelated/pipecat/commit/3fdc031d2539ad4a57b349750db5eb9b009d81b5)
  `3fdc031d2539ad4a57b349750db5eb9b009d81b5` used `moq-rs` 0.22.1 and
  `moq-ffi` 0.22.11.
- [Browser](https://github.com/kixelated/pipecat-client-web-transports/commit/15f52652a6c5f1d53d54953aa86a20787d288a29)
  `15f52652a6c5f1d53d54953aa86a20787d288a29` used the built transport with
  `@pipecat-ai/client-js` 1.20.0, `@moq/net` 0.22.3, `@moq/hang`,
  `@moq/json` and `@moq/publish` 0.22.2, and `@moq/watch` and
  `@moq/signals` 0.22.1.

| Check | Direct serve | Relay 0.22.6 |
| --- | --- | --- |
| Connect | Passed with the raw `POST /start` response and self-signed pin | Passed anonymously and with separate path-scoped JWTs over WebTransport |
| WebSocket fallback | Not run, the bot only listens on UDP | Passed with and without JWTs on a browser port with no UDP listener |
| `client-ready` → `bot-ready` and bidirectional RTVI | Passed | Passed |
| Mic Opus → nonzero 16 kHz PCM and burst Opus → browser | Passed | Passed |
| Barge-in with buffered audio | **Failed** | **Failed** on WebTransport and WebSocket |
| Browser dials before listener starts | Passed in 817 ms | Passed in 832 ms |
| Relay restart and replay deduplication | Not run, no relay | Passed on all four auth and browser transport combinations |
| Client and bot each initiate `session-ending` | Passed | Passed |

The Python runner used `-t moq`. For JWT calls, `moq auth serve` 0.22.11
verified separate tokens for the two peers. Each could publish its own
path and subscribe to the other. For fallback, the relay listened on
different QUIC and HTTP ports. The browser dialed the HTTP port, where
WebTransport failed and WebSocket succeeded. Python stayed on QUIC.

All eight local calls negotiated `moq-lite-07` with track-level DEFLATE. One
version-only connection to `https://cdn.moq.dev/anon` also negotiated
`moq-lite-07`. For the two browser-first calls we pinned a known
certificate in advance because `/start` waits for the listener. Chromium
failed its first dial in both cases and retried within
`relayRetryTimeoutMs = 60000`. On each relay restart Python dropped four
replayed records, both peers delivered each request and reply once, and
the bot heard the mic and the browser played a fresh 900 Hz tone.
There were no renderer crashes or Python unretrieved-task warnings.

The deterministic bot sent two seconds of 600 Hz PCM at 24 kHz in a burst.
The browser decoded 48 kHz Opus at the correct pitch on a 44.1 kHz output.
After `cut_audio()` and the browser's `user-started-speaking` reset, the
old tone was still present over 1.7 s later, delaying the 1200 Hz reply.
[Issue #15225](https://github.com/moq-dev/moq/issues/15225) reproduces
this with `Watch.Player.reset()` alone. Encoded lookahead survives the
ring reset. Neither fork carries a workaround.

After the paired run passes on a published 0.22.x fix, update the evidence
above before opening upstream PRs.

1. **Open coordinated upstream PRs:**
   - Open the `pipecat-ai/pipecat` and
     `pipecat-ai/pipecat-client-web-transports` PRs from the E2E-verified
     `kixelated/*` `moq/0.22` branches (following Pipecat's contribution and
     AI policy).
   - Include the passing Playwright results above and call out the
     coordinated Python + JS upgrade requirement (because
     `0.22.x` drops `0.5.x` app-level JSON DEFLATE in favor of track-level
     `deflate`, while older `moq-lite-06` relays still work via plain-frame
     fallback).
2. **Bump `pipecat-prebuilt`:**
   - Once `@pipecat-ai/moq-transport` publishes to npm, open the bump PR in
     `pipecat-ai/pipecat-prebuilt` and verify the prebuilt client connects
     cleanly to a `0.22.x` Pipecat bot.

Public API: none. Wire: none (in `moq-dev/moq`).

## Required

- [Recheck Pipecat 0.22.x barge-in and paired calls after the playback fix](/quest/0.22.0/release/pipecat/e2e-validation.md) -
  proves the paired `kixelated/*` branches over real WebTransport and
  `moq-relay` before opening upstream PRs

## Waiting

- Maintainer (action): open and coordinate the upstream PRs on
  `pipecat-ai/pipecat` and `pipecat-ai/pipecat-client-web-transports` from
  the validated `kixelated/*` branches, then bump
  `@pipecat-ai/moq-transport` in `pipecat-ai/pipecat-prebuilt` once npm
  publishes it. Verify with `gh pr view` that all three upstream PRs are
  merged and `pipecat-prebuilt` connects cleanly to a `0.22.x` bot.
