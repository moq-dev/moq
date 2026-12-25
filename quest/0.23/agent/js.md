# [L] Implement the @moq/agent TypeScript package

## Goal

A `@moq/agent` TypeScript package (`js/agent`) implements the same pure-MoQ
conversational agent wire format as `rs/moq-agent` on top of `@moq/publish`,
`@moq/watch`, `@moq/hang`, `@moq/json`, `@moq/net`, and `@moq/signals`, keeping
`@moq/hang` free of agent types. Browser and Node apps can connect to any
`moq-agent` broadcast for voice, text, or multimodal conversations (publishing
mic/camera, prompts, and token-bound interrupt signals; playing agent
audio/video, transcripts, live turn state, and streamed turn text with
`moq-hang-05` rendition `start`/`end` barge-in), join multi-participant agent
rooms, or subscribe as read-only 1-to-N fanout spectators.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of
[#13805](https://github.com/moq-dev/moq/issues/13805)):

- ✅ Support server-side Node/Bun headless audio ONLY through this `@moq/agent`
  quest on top of `@moq/publish` and `@moq/watch` (explicitly reconciling the
  contradiction between `doc/lib/js/index.md:64`, which says "`@moq/watch` and
  `@moq/publish` are browser-only", and this quest's Goal), while splitting
  voice turn-end flush into
  [`/quest/0.22.x/publish-audio-voice-flush.md`](/quest/0.22.x/publish-audio-voice-flush.md),
  folding the public played-audio PCM output tap into
  [`/quest/0.24/browser-wasm-aec.md`](/quest/0.24/browser-wasm-aec.md), and
  dropping codec backend name stats (rejected: keeping
  `@moq/publish`/`@moq/watch` browser-only without Node/Bun support in the
  agent quest, or creating a standalone headless audio package).

Decided 2026-12-07 (maintainer, `/quest-plan` redesign after closing
[moq-dev/moq#10827](https://github.com/moq-dev/moq/pull/10827)):

- ✅ Keep agent catalog extension and track schemas in `js/agent` via
  `z.extend(Catalog.RootSchema, ...)`, leaving `@moq/hang` untouched (rejected:
  exporting `@moq/hang` `Agent`).
- ✅ Implement the pure-MoQ multi-track wire format defined with
  [Implement the moq-agent Rust crate](/quest/0.23/agent/rust.md) (`state`
  `moq-json` snapshot with opaque per-turn `token`, Group-per-turn `turns` with
  explicit terminal outcome frame `complete`/`interrupted`, Group-per-prompt
  `prompts` bounded by group count with range-subscribe reconnect, Broadcast
  `Identity` for restarts); drop `"to"` addressing, client-side tool calls, and
  hardcoded `Measurement` telemetry from v1.
- ✅ Rely on `moq-hang-05` rendition `start`/`end`/`timescale` windows in
  `@moq/watch`
  ([Hang rendition start/end windows](/quest/0.23/hang-rendition-window.md))
  for instant barge-in truncation rather than app-driven `reset()` calls or
  unfinished-track-end cutting.

Decided 2026-11-27 (maintainer, `/quest-plan`, retained):

- ✅ Ship `@moq/agent` in TypeScript alongside Rust `moq-agent` under the same
  wire format so web clients speak native MoQ directly instead of maintaining
  ad-hoc RTVI glue (rejected: Rust-only first).

Guidance:

- **Client session API:**
  - Compose `@moq/publish` (mic audio, optional camera/screen video, `prompts`
    unscaled Group-per-prompt track bounded by group count, and `state`
    snapshot track echoing `{ "interrupt": { "token": activeTurnToken } }`) and
    `@moq/watch` (auto-configuring `lookahead` for faster-than-real-time TTS
    bursts; `moq-hang-05` rendition `start`/`end` handles barge-in cutover
    cleanly for both active participants and generic `moq-hang-05` spectators).
  - Expose reactive `@moq/signals` state for active `turn` (`id`, `token`,
    `phase`, `audio`), streamed `turns` text (reading explicit terminal
    `complete`/`interrupted` outcomes and surfacing missing terminal frames as
    `unknown`, with recent turn history via `SUBSCRIBE` ranges), and Hang
    structured transcripts.
- **Fanout & multi-participant support:** support read-only 1-to-N spectator
  consumption (zero publish side needed), 1:1 dedicated sessions (announce
  request broadcast under a prefix and subscribe to the spawned `.agent.hang`
  broadcast), and multi-participant room prefixes alongside `@moq/room`.
- **Reconnect & restart resilience:** resume `prompts` and `turns` via native
  MoQ `SUBSCRIBE` ranges across transport reconnects, and reset state cleanly
  when a peer's Broadcast `Identity` (or broadcast handle) changes.
- **Node/Bun headless audio & docs reconciliation:** make the audio publish and
  watch path used by `@moq/agent` work headlessly in Node and Bun without
  browser DOM/WebAudio globals (`AudioContext`, `AudioWorklet`): accept direct
  PCM frames/buffers into `@moq/publish` audio encoding and expose decoded PCM
  output from `@moq/watch` audio decoding, and wire a local server-side Opus
  codec backend (bundled local Wasm/native Opus codec or Node/Bun WebCodecs
  polyfill loaded from local package assets rather than a hosted worker/Wasm
  URL so `AudioEncoder`, `AudioDecoder`, and `AudioData` work offline in Node
  and Bun). Update `doc/lib/js/index.md` (which currently states at `:64` that
  `@moq/watch` and `@moq/publish` are browser-only) so the documented
  server-side support matches the implementation.
- **Verification:**
  - Exercise the shared JSON fixtures in `rs/moq-agent/fixtures/` from Bun
    tests so Rust and TypeScript schemas stay in lockstep.
  - Unit tests on a mocked clock covering barge-in rendition window cutover,
    Group-per-turn terminal outcomes (`complete`, `interrupted`, `unknown` on
    truncation/reset), token-bound interrupts across agent restarts, prompt
    range-subscribe reconnect with group-count bounds, broadcast Identity
    restart, and read-only spectator mode.
  - Automated Node and Bun headless publish-to-watch audio round-trip tests
    (PCM in through `@moq/publish`, over loopback/relay, to decoded PCM out
    from `@moq/watch`) with no browser DOM/WebAudio globals or network-fetched
    worker/Wasm URLs.
  - Cross-language interop test pairing Rust `moq-agent` with JS `@moq/agent`
    (faster-than-real-time audio pacing, barge-in `start`/`end` rotation,
    streamed turns, prompts, and 1-to-N fanout).

Public API: a new `@moq/agent` workspace package (`js/agent`). Wire: implements
the MoQ-native agent track format alongside `rs/moq-agent`.

## Required

- [Implement the moq-agent Rust crate](/quest/0.23/agent/rust.md) - shared fixtures and Rust peer for cross-language interop tests
- [Hang rendition start/end windows for barge-in, splicing, and DVR](/quest/0.23/hang-rendition-window.md) - Watch truncates queued audio at Hang rendition `end` on barge-in

## Related

- [Flush pending audio frames at voice turn end in @moq/publish](/quest/0.22.x/publish-audio-voice-flush.md) - sibling split from `#13805` (voice turn-end flush)
- [Browser Acoustic Echo Cancellation via wasm32 Sonora AEC3 AudioWorklet](/quest/0.24/browser-wasm-aec.md) - sibling split and `## Closes` owner for `#13805` (public played-audio PCM output tap)
- [#13805](https://github.com/moq-dev/moq/issues/13805) - source issue (Node/Bun headless audio support)
