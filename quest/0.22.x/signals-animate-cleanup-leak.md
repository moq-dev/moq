# [XS] Keep Effect.animate and Effect.timer cleanup state O(1)

## Goal

Keep `@moq/signals`'s `Effect.animate` (and `Effect.timer`) cleanup state O(1) per pending callback so self-rearming render loops (such as `@moq/watch`'s caption overlay and buffer control) stop accumulating one retained closure per painted frame on stable effects, with no public API change.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11093](https://github.com/moq-dev/moq/issues/11093). Placed in `0.22.x` as a Wave 1 patch-safe memory-leak fix in shipped `@moq/signals`.

Verified state on `main`:
- `js/signals/src/index.ts:986-1000` (`Effect.animate`) appends a new cancel closure to `this.#dispose` (`index.ts:1163-1177`) on every call and never removes it when the frame fires (unlike `Effect.spawn` at lines 965-967 and `Effect.run` at lines 1058-1060, which remove settled entries). It also runs `fn(now)` at line 994 before clearing `animate = undefined` at line 995.
- `js/signals/src/index.ts:971-983` (`Effect.timer`) has the same `#dispose` accumulation pattern.
- Verified self-rearming callers on `main`: `js/watch/src/text/renderer.ts:349-359`, `js/watch/src/ui/components/buffer-control.ts:190-197`, plus [moq-dev/moq#10642](https://github.com/moq-dev/moq/pull/10642)'s CEA-608 tick.

Implementation guidance:
- Remove fired `Effect.animate` and `Effect.timer` entries when they fire (or track pending rAF/timer IDs in a per-effect `Set` cleared by a single cleanup registered once per run), clearing the handle before invoking `fn` so closing the effect synchronously inside `fn` does not cancel an already-fired handle.
- Add unit tests in `js/signals` verifying that N self-rearming `Effect.animate` / `Effect.timer` ticks do not grow cleanup state, and that closing the effect cancels any still-pending callback.

Public API: none. Wire: none.

## Closes

- [#11093](https://github.com/moq-dev/moq/issues/11093)
