# Adopt kodecs async submit/receive rings in moq-video

## Goal

`moq-video` migrates its VA-API and NVENC/NVDEC backends to the breaking `kodecs-vaapi` and `kodecs-nvenc` async submit/receive ring APIs at queue depth 1, keeping today's zero-frame-buffered encode latency (each frame's output ready before the next `encode` call) and reusing caller-owned staging/readback buffers where the new APIs eliminate per-frame allocations.

Non-goals: adding a public queue-depth configuration API; buffering frames across `encode` calls (which would add a frame of latency and break `Backend::rehearsal`); exposing `kodecs-vaapi` or `kodecs-nvenc` types publicly.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13809](https://github.com/moq-dev/moq/issues/13809)): ✅ split into two parallel `[M]` quests (one for VA-API, one for NVENC/NVDEC, each waiting on its own published `kodecs` release), keeping queue depth at 1 and deferring any public queue-depth configuration API (rejected: adding public queue-depth configuration now; closing until `kodecs` ships).

Whichever child quest lands second deletes this empty group README and closes [#13809](https://github.com/moq-dev/moq/issues/13809).

Public API: none. Wire: none.

## Related

- [#13809](https://github.com/moq-dev/moq/issues/13809) - closed when whichever child lands second deletes this empty group README
