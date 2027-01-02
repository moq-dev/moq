# Adopt MoQ 0.22.x in Pipecat

## Goal

Pipecat's Python server transport (`pipecat-ai/pipecat`, currently pinned to
`moq-rs~=0.5.1`) and browser client transport
(`pipecat-ai/pipecat-client-web-transports` `@pipecat-ai/moq-transport`,
currently pinned to `@moq/*` `0.2.4`–`0.6.6`) run on the published MoQ
`0.22.x` packages (`moq-rs` `0.22.1` / `moq-ffi` `0.22.11` and `@moq/*`
`0.22.x`), are verified end-to-end over real QUIC/WebTransport and a real
`moq-relay` `0.22.x` in headless Chromium, and land upstream along with the
`@pipecat-ai/moq-transport` bump in `pipecat-ai/pipecat-prebuilt`.

Non-goals:

- Bundling unmerged voice-timeline or audio-track-rotation work from
  `kixelated/pipecat`'s `moq/voice-timeline` branch into the upstream
  `0.22.x` port.
- Targeting unreleased `main` (`0.23` breaking) APIs; pin and build strictly
  against the published `0.22.x` (`origin/release`) packages on PyPI and npm.
- Maintaining wire backwards compatibility with `0.5.x` Pipecat peers on the
  compressed transcript track.
- Adding a permanent Pipecat CI job inside `moq-dev/moq`.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` Round 1):

- ✅ Plan coordinated `0.22.x` adoption quests under
  [quest/0.22.0/release/](/quest/0.22.0/release/README.md): prepare and test
  the ports on the owned `kixelated` forks first, validate them paired
  end-to-end, and gate opening upstream `pipecat-ai/*` PRs behind a
  `Maintainer (action)` wait (rejected: in-repo harness only; skipping
  `0.22.x` for `0.23`).
- ✅ Move RTVI transcript compression from removed app-level JSON DEFLATE to
  track-level `deflate` (`moq.Compression.deflate()` /
  `{ compression: "deflate" }`), matching `0.22.x` and
  [`moq-dev/demos`](https://github.com/moq-dev/demos) `voice/`. Because
  `0.22.x` JSON consumers do not inflate `0.5.x` app-compressed frames (and
  `0.5.x` consumers expect them), Python and JS peers must upgrade together.
  Older (`moq-lite-06` and earlier) relays and hops still work because
  `TrackInfo::serve` serves them plain inflated frames while `moq-lite-07`
  hops carry compressed frames (rejected: dropping track-level compression on
  the transcript track).
- ✅ Base the Python port cleanly off upstream `pipecat-ai/pipecat` `main`,
  reusing binding-port lessons from `kixelated/pipecat` without carrying
  unrelated timeline or track-rotation diffs (rejected: rebasing on
  `moq/voice-timeline`).

Split across four quests:

1. The [Python port](https://github.com/kixelated/pipecat/commit/3fdc031d2539ad4a57b349750db5eb9b009d81b5)
   is ready on `moq/0.22`. Pipeline tests and real serve and relay calls passed
   with `moq-rs` 0.22.1.
2. The [browser port](https://github.com/kixelated/pipecat-client-web-transports/commit/15f52652a6c5f1d53d54953aa86a20787d288a29)
   is ready on `moq/0.22`. The workspace build, lint and unit tests passed.
3. [e2e-validation.md](/quest/0.22.0/release/pipecat/e2e-validation.md)
   (`[S]`) waits for a published 0.22.x playback fix. The paired Chromium
   run passed except for [barge-in](https://github.com/moq-dev/moq/issues/15225)
   in both serve and relay mode.
4. [upstream-landing.md](/quest/0.22.0/release/pipecat/upstream-landing.md)
   (`[S]`): coordinate upstream PRs in `pipecat-ai/pipecat`,
   `pipecat-ai/pipecat-client-web-transports`, and
   `pipecat-ai/pipecat-prebuilt` behind a `Maintainer (action)` wait once
   paired E2E validation passes.

Public API: none. Wire: none (in `moq-dev/moq`; downstream Pipecat moves
RTVI transcript compression from app-level JSON DEFLATE to track-level
`deflate`).

## Related

- [Publish and adopt the 0.22 line](/quest/0.22.0/release/README.md) - parent
  adoption epic
- [moq.dev's hosted demos run the cut](/quest/0.22.0/release/demos-deploy.md) -
  sibling `0.22.x` downstream adoption quest
