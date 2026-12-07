# [L] Implement the moq-agent Rust crate

## Goal

A `moq-agent` Rust crate implements the [MoQ agent wire spec](/drafts/draft-lcurley-moq-agent.md)
for both agent servers/workers and native clients over `moq-net`, `hang`,
`moq-audio`, and `moq-json`. An agent publishes one fanout-capable `hang`
broadcast (with faster-than-real-time audio pacing, barge-in track rotation,
structured transcripts, multimodal text/tool/turn events, and an optional
latency timeline window) and consumes one or many participant broadcasts over
`Origin` prefixes, supporting both shared multi-input room sessions and
dedicated per-request worker spawning.

## Plan

Decided 2026-12-06 (maintainer):

- At barge-in, drop the outgoing audio producer without finishing it and
  withdraw its rendition from the catalog. Publish a new `<name>-<n>`
  rendition when the next turn's audio is ready, anchored at current media
  time. Keep the broadcast live through both steps.

Decided 2026-11-27 (maintainer, `/quest-plan`):

- ✅ Generic MoQ-to-MoQ Rust crate with no provider-specific WebSocket
  bridges baked in (rejected: bundling a Deepgram Voice Agent bridge inside
  `moq-dev/moq`).
- ✅ Built on `hang` broadcasts and `catalog.json` extension, multimodal
  (audio, optional video, transcripts, text prompts/replies, tool calls, turn
  events), barge-in audio track rotation, `Origin` prefix room and
  per-session worker modes, and optional standardized latency timeline
  window.

Guidance:

- **Faster-than-real-time audio producer & barge-in rotation:** port the
  lessons proven in the Pipecat MoQ transport into a clean Rust handle on top
  of `moq-audio`:
  - Encode outgoing audio as 48 kHz Opus (avoiding Chrome WebCodecs sample
    rate mismatches) with bounded lookahead pacing (e.g. default 25 s cap,
    staying below typical 30 s player drop ceilings).
  - Re-anchor the encoder epoch after idle turn gaps (e.g. > 250 ms) so
    silence between turns never inflates the player's jitter floor.
  - On interruption retire and publish in two steps as described above.
    Capture track generation before any pacing sleep so a stale chunk
    never lands on the successor.
- **Event track & timeline window:** publish and consume the bounded
  compressed `moq-json` window conversation track (text prompts/replies,
  tool calls and results, turn state, barge-in, session end) with
  checkpointing, replay of only unacknowledged prompts and pending tool
  calls/results (`seq`/`epoch` deduplication across reconnects), and sender
  backpressure at the per-peer bound, as defined in
  the [agent draft](/drafts/draft-lcurley-moq-agent.md). Provide an optional typed latency
  timeline producer/consumer (`moq-json` window) bounded to the latest
  exchange.
  Compress both windows by default, but leave it the publisher's choice: the
  draft makes compression a SHOULD, and moq-flate's rules decide when a
  publisher must not compress (such as secrets beside attacker-influenced
  text).
- **Multi-input & worker spawning over `Origin` prefixes:**
  - **Room / multi-input mode:** subscribe to participant broadcasts matching
    an `Origin` prefix and yield typed per-participant input streams (audio,
    optional video, text prompts, tool results, client turn signals) tagged
    by broadcast path/identity, while publishing one fanout agent broadcast.
  - **Dedicated worker mode:** watch an `Origin` prefix for newly announced
    request broadcasts (or lazy subscriptions to session paths) and hand each
    to a caller-owned session task, leaving admission, auth, and quotas to
    the embedding service.
- **API & tests:** follow `AGENTS.md` and `REVIEW.md` (single lifecycle enum
  per session/turn state, no callback parameters, return handles/streams,
  bound all per-peer state). Write deterministic unit tests on a manual/paused
  clock covering lookahead pacing, barge-in track rotation with the
  successor anchored at the media time its first audio is ready, idle
  re-anchoring, reconnect deduplication, multi-input attribution,
  fanout to multiple subscribers, and optional timeline window pruning.
- **Agent draft follow-ups:** the draft froze with review notes left in
  [moq-dev/moq#11031](https://github.com/moq-dev/moq/issues/11031) and schema
  gaps in [moq-dev/moq#10941](https://github.com/moq-dev/moq/issues/10941);
  settle them as this crate reads and writes the windows.

Public API: a new `moq-agent` workspace crate. Wire: implements
the [agent draft](/drafts/draft-lcurley-moq-agent.md).
