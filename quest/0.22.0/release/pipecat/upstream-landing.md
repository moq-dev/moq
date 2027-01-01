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

1. **Open coordinated upstream PRs:**
   - Open the `pipecat-ai/pipecat` and
     `pipecat-ai/pipecat-client-web-transports` PRs from the E2E-verified
     `kixelated/*` `moq/0.22` branches (following Pipecat's contribution and
     AI policy).
   - Include the paired Playwright E2E evidence from
     [e2e-validation.md](/quest/0.22.0/release/pipecat/e2e-validation.md)
     and call out the coordinated Python + JS upgrade requirement (because
     `0.22.x` drops `0.5.x` app-level JSON DEFLATE in favor of track-level
     `deflate`, while older `moq-lite-06` relays still work via plain-frame
     fallback).
2. **Bump `pipecat-prebuilt`:**
   - Once `@pipecat-ai/moq-transport` publishes to npm, open the bump PR in
     `pipecat-ai/pipecat-prebuilt` and verify the prebuilt client connects
     cleanly to a `0.22.x` Pipecat bot.

Public API: none. Wire: none (in `moq-dev/moq`).

## Required

- [Validate paired Pipecat 0.22.x end-to-end in headless Chromium](/quest/0.22.0/release/pipecat/e2e-validation.md) -
  proves the paired `kixelated/*` branches over real WebTransport and
  `moq-relay` before opening upstream PRs

## Waiting

- Maintainer (action): open and coordinate the upstream PRs on
  `pipecat-ai/pipecat` and `pipecat-ai/pipecat-client-web-transports` from
  the validated `kixelated/*` branches, then bump
  `@pipecat-ai/moq-transport` in `pipecat-ai/pipecat-prebuilt` once npm
  publishes it. Verify with `gh pr view` that all three upstream PRs are
  merged and `pipecat-prebuilt` connects cleanly to a `0.22.x` bot.
