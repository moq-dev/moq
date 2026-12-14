# [S] Bound live WebCodecs audio backlog before it poisons A/V delay

## Goal

Live audio encoding in `js/publish/src/audio/encoder.ts` bounds outstanding WebCodecs `AudioEncoder` work so a transient renderer slowdown sheds excess live audio with clean discontinuities instead of queuing seconds of stale PCM that permanently inflate catalog audio delay and shared A/V playout delay.

Non-goals: weakening `order.ts`'s monotonic measured catalog delay for real steady-state rendition skew, dropping intentional raw history draining, or changing the wire/catalog format.

## Plan

- In `js/publish/src/audio/encoder.ts`, live `take()` -> `submit()` pushes onto `owed` and calls `encoder.encode(frame)` without checking `encoder.encodeQueueSize` or live `owed` depth (unlike `js/publish/src/video/encoder.ts`, which sheds frames when `encoder.encodeQueueSize > 0`). During a renderer slowdown (reproduced at `cdc90e0484` with 619 queued inputs / >12 s audio lag, and independently by holding `AudioEncoder` callbacks for 4 s), stale live audio drains seconds late and permanently raises catalog audio delay and shared A/V playout delay in `order.ts`.
- Bound live encode backlog in `js/publish/src/audio/encoder.ts`:
  - Shed incoming live frames once outstanding live `AudioEncoder` work exceeds a small bounded budget, cutting the epoch cleanly (`cut()`) so decoders and `order.ts` see a clean discontinuity rather than stretched or late audio.
  - Keep intentional raw history (`drain()` / `#history` frames) exempt from live shedding so retained history still drains intact.
  - Preserve sample timing, discontinuity ordering in `owed`, and codecs that buffer multiple inputs before emitting a chunk (e.g. AAC/Opus priming lookahead — do not cap so tightly that normal lookahead frames get dropped).
  - Ensure stale frames already queued before/during a transient stall cannot permanently poison the advertised catalog delay once live shedding engages or the encoder recovers.
- Add a deterministic controlled-slow-encoder unit test in `js/publish` covering bounded outstanding work, discontinuity handling, and post-stall delay recovery alongside the existing history and real rendition skew tests, confirming the test fails on the unbounded path.

Public API: none. Wire: none.

## Closes

- [#11636](https://github.com/moq-dev/moq/issues/11636)
