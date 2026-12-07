# [L] Implement the moq-agent Rust crate

## Goal

A `moq-agent` Rust crate (`rs/moq-agent`) implements a pure-MoQ conversational
agent wire format for agent servers/workers and native clients over `moq-net`,
`hang`, `moq-audio`, and `moq-json`, keeping `rs/hang` free of agent types. An
agent publishes one 1-to-N fanout Hang broadcast (faster-than-real-time audio
with `moq-hang-05` rendition `start`/`end` barge-in, optional video, structured
transcripts, a `state` snapshot track, and a Group-per-turn `turns` track) and
consumes one or many participant broadcasts over `Origin` prefixes in shared
room mode or dedicated per-request worker mode.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` redesign after closing
[moq-dev/moq#10827](https://github.com/moq-dev/moq/pull/10827)):

- ✅ Keep agent catalog extension and track types in `rs/moq-agent` via
  `hang::Catalog<AgentExt>`, leaving `rs/hang` untouched (rejected: exporting
  `hang::agent` in core `hang`).
- ✅ Embrace native MoQ tracks and groups (Broadcast `Identity` for session
  restarts, `state` `moq-json` snapshot with per-turn opaque `token` for
  incarnation-safe interrupts, Group-per-turn `turns` with explicit terminal
  outcome frame, Group-per-prompt `prompts` with range-subscribe reconnect);
  drop `"to"` addressing, manual `epoch`/`seq`/`pending[]`/`acks`/checkpoints,
  client-side tool calls, and hardcoded `Measurement` latency telemetry from v1.
- ✅ Use `moq-hang-05` rendition `start`/`end`/`timescale` windows (entry
  `version: 5`) on barge-in: set `end` on the outgoing rendition to the
  playhead-equivalent media time, finish the outgoing track cleanly, add
  `<name>-<n>` with `start` when the next turn's audio is ready, and prune
  retired renditions and their tracks under a broadcast-level duration + count
  cutoff, keeping the broadcast live through both steps (rejected: cutting on
  unfinished track end `Err`; removing renditions immediately).

Decided 2026-11-27 (maintainer, `/quest-plan`, retained):

- ✅ Generic MoQ-to-MoQ Rust crate with no provider-specific WebSocket bridges
  baked in (rejected: bundling a Deepgram Voice Agent bridge inside
  `moq-dev/moq`).
- ✅ Built on Hang broadcasts with standard audio, optional video, and
  `transcript` text renditions, plus `Origin` prefix room and dedicated worker
  modes.

Guidance:

- **Catalog extension (`hang::Catalog<AgentExt>`):**
  - Optional root `agent` section:
    `{ "version": 1, "role": "agent" | "participant", "state"?: string, "turns"?: string, "prompts"?: string }`.
  - Recommend `.agent.hang` suffix for agent output broadcasts; discovery
    confirms `agent.role` from the catalog. Ignore an unsupported
    `agent.version` so base Hang media stays readable.
  - Add shared JSON parity fixtures under `rs/moq-agent/fixtures/` covering
    valid and invalid catalog extensions and track payloads so `js/agent` tests
    against the exact same fixtures.
- **MoQ-native track model (1-to-N fanout, no per-individual replies):**
  - **Session restarts:** use the MoQ broadcast's `Identity` (and handle
    `BroadcastConsumer` replacement cleanly when an older relay omits
    `Identity`); never stamp `"epoch"` into record payloads.
  - **Agent `state` track (`moq-json` `snapshot`, high priority):**
    `{ "turn"?: { "id": u53, "token": string, "phase": "listening" | "thinking" | "speaking", "audio"?: string } }`.
    `token` is an opaque unique per-turn string that cannot collide across
    agent restarts. Late joiners and spectators learn the active turn, token,
    phase, and audio rendition in one frame with zero application checkpoints.
  - **Agent `turns` track (unscaled `Timescale = 0`, 1 Group per turn):**
    Group Start = monotonic `turn_id` (`u53`). Stream frames carry
    `{ "text": string }` deltas, followed by a terminal outcome frame
    `{ "done": "complete" | "interrupted" }`, and the publisher finishes the
    Group cleanly (`GROUP_END` + `FIN`) for both completed and interrupted
    turns. Receivers treat a Group ending without a terminal frame (congestion
    reset, eviction, prefix-only copy, or `moq-lite-06` without `GROUP_END`) as
    an unknown/incomplete outcome rather than an interruption. Because
    scale-less tracks have no timestamp age in `moq-lite`, bound publisher
    retention explicitly by group count (evicting oldest groups past `N`) so
    relays and publishers stay bounded while serving recent turn history via
    `SUBSCRIBE` ranges (no `textFinal` duplication). Spoken word-aligned
    transcripts stay standard Hang `text` (`format: "transcript"`).
  - **Participant `state` track (`moq-json` `snapshot`, high priority):**
    `{ "interrupt"?: { "token": string } }`. The agent accepts an interrupt
    only when `interrupt.token` matches its currently active turn's `token`, so
    a stale interrupt snapshot left over across an agent restart can never cut
    unrelated speech.
  - **Participant `prompts` track (unscaled `Timescale = 0`, 1 Group per
    prompt):** Group Start = monotonic `seq` (`u53`); frame 0 carries
    `{ "text": string }` followed by `GROUP_END` + `FIN`. Bound publisher
    retention explicitly by group count (since scale-less tracks have no
    `moq-lite` timestamp age); on reconnect, the agent resumes with a native
    MoQ `SUBSCRIBE` range `[last_processed_seq + 1, infinity)` (zero `acks`,
    `receipts`, `pending[]`, or `"to"` fields).
  - Compress JSON tracks by default where appropriate per `moq-flate` (`SHOULD`,
    publisher's choice).
- **Faster-than-real-time audio producer & barge-in rendition windows:**
  - Encode outgoing audio as 48 kHz Opus with bounded lookahead pacing (e.g.
    default 25 s cap, staying below typical 30 s player drop ceilings) and
    re-anchor after idle turn gaps (e.g. > 250 ms) so silence never inflates
    the player's jitter floor.
  - Define playhead-equivalent media time for a write-ahead stream anchored at
    `(pts_anchor, wall_anchor)` as `pts_anchor + (now - wall_anchor)` (never
    the PTS of the last written faster-than-real-time chunk).
  - On barge-in, set `end` on the outgoing audio rendition to that
    playhead-equivalent media time (using `start`/`end`/`timescale` and entry
    `version: 5` from
    [Hang rendition start/end windows](/quest/0.23.0-wire/hang-rendition-window.md))
    and finish its track cleanly (`producer.finish()`), letting `end` perform
    the media cut while keeping the retired track sealed for DVR/late readers.
    Publish the successor `<name>-<n>` with `start` at or above that media time
    once the next turn's first audio is ready, capturing track generation
    before any pacing sleep so a stale chunk never lands on the successor.
  - Apply a broadcast-level retention cutoff (both duration and a max count `N`
    of retained ended renditions, dropping the oldest first) to remove expired
    renditions from `catalog.json` and drop their underlying tracks, so rapid
    participant-triggered barge-ins cannot bloat the catalog or track cache.
- **Multi-input & worker spawning over `Origin` prefixes:**
  - **Room / multi-input mode:** subscribe to participant broadcasts matching
    an `Origin` prefix and yield typed per-participant inputs (audio, optional
    video, prompts, interrupt signals) attributed by broadcast path, while
    publishing one 1-to-N fanout agent broadcast.
  - **Dedicated worker mode:** watch an `Origin` prefix for announced request
    broadcasts (or lazy subscriptions to output paths) and hand each to a
    caller-owned session task, leaving admission, auth, and quotas to the
    embedding service.
- **API & tests:** follow `AGENTS.md` and `REVIEW.md` (single lifecycle enum
  per session/turn state, return handles/streams rather than callbacks, bound
  all per-peer state). Write deterministic tests on a manual/paused clock
  covering lookahead pacing, barge-in `start`/`end` rotation at
  playhead-equivalent media time, clean finish + broadcast-level duration/count
  pruning of retired renditions, idle re-anchoring, Group-per-turn terminal
  outcomes (`complete`, `interrupted`, unknown on truncation/reset),
  token-bound interrupts ignoring stale post-restart snapshots, prompt
  range-subscribe reconnect recovery with group-count bounds, broadcast
  Identity restart, multi-input room attribution, and 1-to-N fanout.

Public API: a new `moq-agent` workspace crate (`rs/moq-agent`). Wire: defines
the v1 MoQ-native agent catalog extension and track conventions (later
documented in `drafts/draft-lcurley-moq-agent.md` once `js/agent` interops).

## Required

- [Hang rendition start/end windows for barge-in, splicing, and DVR](/quest/0.23.0-wire/hang-rendition-window.md) - adds `moq-hang-05` `start`/`end`/`timescale` rendition windows for barge-in
