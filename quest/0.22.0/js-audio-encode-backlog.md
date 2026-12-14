# [S] Bound live WebCodecs audio backlog and stop transient stalls from latching A/V delay

## Goal

Live audio encoding in `js/publish/src/audio/encoder.ts` bounds outstanding WebCodecs `AudioEncoder` work with clean timeline discontinuities, and `js/publish/src/order.ts` does not permanently latch a transient encoder or callback stall spike as the broadcast's catalog audio delay and shared A/V playout delay floor.

Non-goals: dropping intentional raw history draining, hiding genuine steady-state rendition skew, or changing the wire/catalog format.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11636](https://github.com/moq-dev/moq/issues/11636)):
- ✅ Bound live audio encode backlog in `js/publish/src/audio/encoder.ts` AND prevent transient callback/main-thread stalls from permanently latching catalog delay in `js/publish/src/order.ts` (rejected: bounding `audio/encoder.ts` only while leaving `order.ts` strictly monotonic; not fixing).

Guidance:

- **Bound live backlog in `js/publish/src/audio/encoder.ts`**:
  - Live `take()` -> `submit()` currently appends to `owed` and calls `encoder.encode(frame)` without checking `encoder.encodeQueueSize` or live `owed` depth (unlike `js/publish/src/video/encoder.ts`, which sheds frames when `encoder.encodeQueueSize > 0`).
  - Shed excess incoming live audio once outstanding live work exceeds a small bounded budget, cutting the epoch cleanly (`cut()`) so decoders see a clean discontinuity rather than seconds of stale queued audio.
  - Keep intentional raw history (`drain()` / `#history`) exempt from live shedding, and allow enough bounded slack for codecs that buffer multiple inputs before emitting a chunk (e.g. AAC/Opus priming lookahead) while preserving sample timing and `owed` ordering.
- **Prevent transient stall latching in `js/publish/src/order.ts` (and/or `encoder.ts` estimator feeding)**:
  - Bounding queue size alone does not stop a multi-second callback/main-thread stall (the issue's second reproduction held `AudioEncoder` output callbacks for 4 s) from emitting stale chunks that permanently raise the catalog delay floor.
  - Ensure transient stall spikes (including chunks delayed across a shed/stall boundary or one-off main-thread stalls) do not permanently poison the advertised catalog delay while preserving accurate steady-state delay estimation for real rendition skew.
- **Verification**:
  - Add deterministic controlled-slow-encoder and held-callback unit tests in `js/publish` covering bounded outstanding work, clean discontinuity handling, and delay recovery alongside existing history and real rendition skew tests, confirming each fails on the unfixed path.

Public API: none. Wire: none.

## Closes

- [#11636](https://github.com/moq-dev/moq/issues/11636)
