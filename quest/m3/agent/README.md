# MoQ conversational agents

## Goal

Conversational AI agents (voice, text, and multimodal) and their clients speak
native MoQ to each other in Rust (`rs/moq-agent`) and TypeScript
(`js/agent`, `@moq/agent`), layered directly on Hang broadcasts while embracing
native MoQ tracks and groups. Agents are 1-to-N fanout publishers (never
unicast per-individual responders) supporting multi-participant `Origin` prefix
rooms, dedicated per-session worker spawning, faster-than-real-time audio with
Hang rendition `start`/`end` barge-in, structured transcripts, streaming turns,
and user text prompts.

Non-goals: vendor-specific WebSocket bridges (such as a Deepgram Voice Agent
bridge that must run on an edge close to the provider), fleet hosting,
admission/billing, protected media, per-individual unicast agent replies,
client-side tool calls in v1 (deferred until core voice, turns, transcripts,
and prompts ship), and hardcoded pipeline latency telemetry (`Measurement` /
`voice.json` milestones) in the v1 wire format.

This README's own work, once the Rust and TypeScript implementations interop,
is generating `drafts/draft-lcurley-moq-agent.md` from the working
implementation (matching `draft-lcurley-moq-mpegts.md`) and writing the
end-user docs: `doc/lib/rs/moq-agent.md`, `doc/lib/js/agent.md`, their index
rows, and updating [MoQ for AI](/doc/concept/use-case/ai.md) to show
`moq-agent` and `@moq/agent` in practice.

## Plan

Decided 2026-12-07 (maintainer, redesign after closing
[moq-dev/moq#10827](https://github.com/moq-dev/moq/pull/10827),
[moq-dev/moq#10941](https://github.com/moq-dev/moq/issues/10941), and
[moq-dev/moq#11031](https://github.com/moq-dev/moq/issues/11031)):

- ✅ Keep `rs/moq-agent` and `js/agent` (`@moq/agent`) inside `moq-dev/moq`,
  and keep `rs/hang` and `js/hang` free of agent types: agent catalog extension
  and track schemas live in `moq-agent` / `@moq/agent` via `hang::Catalog<E>`
  and `z.extend(Catalog.RootSchema, ...)`, matching how `mpegts` lives in
  `moq-mux` (rejected: exporting `hang::agent` / `@moq/hang` `Agent`; creating
  a separate `moq-dev/agent` repository; moving to `kixel-ai/kixel.ai`).
- ✅ Code-first, MoQ-native multi-track wire redesign: delete the spec-first
  `spec.md` bottleneck and generate `draft-lcurley-moq-agent.md` from the
  working Rust + JS implementation here once interop passes (rejected: freezing
  an unimplemented IETF draft ahead of code).
- ✅ Embrace native MoQ tracks and groups instead of multiplexing everything
  into one double-checkpointed `moq-json` window:
  - Broadcast `Identity` handles session restarts; `state` carries an opaque
    per-turn `token` that `interrupt` echoes so stale interrupts cannot cut a
    restarted agent's turns.
  - `state` (`moq-json` `snapshot`, high priority) carries live turn state and
    participant interrupt signals with zero application checkpoints.
  - `turns` (unscaled track, 1 Group per turn keyed by `turn_id`, bounded by
    group count) streams reply text and writes an explicit terminal outcome
    frame (`complete` or `interrupted`) before finishing the Group cleanly, so
    relays cache from frame 0 and delivery loss cannot be confused with an
    interruption (no `textFinal` duplication).
  - `prompts` (unscaled track, 1 Group per prompt keyed by `seq`, bounded by
    group count) delivers user text prompts; reconnect recovery uses native MoQ
    `SUBSCRIBE` ranges against retained groups (no `acks`, `receipts`,
    `pending[]`, or `"to"` fields).
  (Rejected: single `events` `moq-json` window with nested checkpoints, `epoch`,
  `seq`, `receipts`, and `"to"` addressing.)
- ✅ Agents are 1-to-N fanout publishers and never reply to individuals; drop
  client-side tool calls and hardcoded pipeline `Measurement` latency telemetry
  from v1 (rejected: per-recipient `"to"` addressing; per-peer tool-call
  broadcasts/tracks in v1; baking 12 cascaded `VAD/LLM/TTS` telemetry
  milestones into v1).
- ✅ Replace unfinished-track-end barge-in cutting with declarative
  `moq-hang-05` rendition `start`/`end`/`timescale` windows (entry
  `version: 5`) in
  [Hang rendition start/end windows](/quest/0.23.0-wire/hang-rendition-window.md):
  on barge-in, set `end` on the outgoing rendition to the playhead-equivalent
  media time, finish its track cleanly, open `<name>-<n>` with `start` when the
  next turn's audio is ready, and prune retired renditions and their tracks
  under a broadcast-level retention cutoff bounded by both duration and count
  (rejected: cutting on unfinished track end `Err`; removing renditions
  immediately on barge-in).

Decided 2026-11-27 (maintainer, `/quest-plan`, retained where not superseded
above):

- ✅ Plan a generic MoQ-to-MoQ `moq-agent` Rust crate (`rs/moq-agent`) and
  TypeScript package (`js/agent`) in `moq-dev/moq`, keeping vendor-specific
  WebSocket edge bridges (such as Deepgram Voice Agent) out of this repository
  (rejected: bundling a Deepgram bridge in `moq-dev/moq`).
- ✅ Layer directly on Hang broadcasts and `catalog.json` (standard audio,
  optional video, and `transcript` text renditions) so generic `moq-hang-05`
  players can play agent media without understanding the agent extension
  (rejected: a standalone non-Hang broadcast format or uncataloged fixed track
  names).
- ✅ Support MoQ fanout, multi-participant `Origin` prefix rooms, and dedicated
  per-request worker spawning over `Origin` announce/subscribe prefixes
  (rejected: 1:1 pairs only; built-in job-queue broker protocol).
