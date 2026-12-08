# [XS] Keep Effect.animate and Effect.timer cleanup state O(1)

## Goal

Keep `@moq/signals`'s `Effect.animate` (and `Effect.timer`) cleanup state O(1) per pending callback so self-rearming render loops (such as `@moq/watch`'s caption overlay and buffer control) stop accumulating one retained closure per painted frame on stable effects, with no public API change.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11093](https://github.com/moq-dev/moq/issues/11093). Placed in `0.22.x` as a Wave 1 patch-safe memory-leak fix in shipped `@moq/signals`.

Verified state on `main`:
- `js/signals/src/index.ts:986-1000` (`Effect.animate`) appends a new cancel closure to `this.#dispose` (`index.ts:1163-1177`) on every call and never removes it when the frame fires (unlike `Effect.run` at lines 1058-1060, which splices its disposer out of `this.#dispose` once disposed).
- `js/signals/src/index.ts:971-983` (`Effect.timer`) has the same `#dispose` accumulation pattern.
- Verified self-rearming callers on `main`: `js/watch/src/text/renderer.ts:349-359`, `js/watch/src/ui/components/buffer-control.ts:190-197`, plus [moq-dev/moq#10642](https://github.com/moq-dev/moq/pull/10642)'s CEA-608 tick.

Implementation guidance:
- Follow `Effect.run`'s `#dispose` self-removal pattern (`js/signals/src/index.ts:1058-1060`), or track pending rAF/timer handles in a per-effect `Set` cleared by a single cleanup registered once per run, removing fired `Effect.animate` and `Effect.timer` entries when their callback runs so `#dispose` stays O(1) per pending callback.
- Add unit tests in `js/signals` verifying that N self-rearming `Effect.animate` / `Effect.timer` ticks do not grow cleanup state, and that closing the effect cancels any still-pending callback.

Public API: none. Wire: none.

## Closes

- [#11093](https://github.com/moq-dev/moq/issues/11093)
