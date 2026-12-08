# [XS] @moq/signals: EventOf infers concrete types for optional DOM on* handlers

## Goal

Narrow `Effect.event` (`EventOf<T, K>`) to infer concrete event types (such as
`TouchEvent`) from optional DOM `on*?:` properties without breaking unknown
event names, eliminating manual casts in consumers like `hang.live`.

Non-goals: inferring events that have no `on<K>` property on the target (such
as `focusin` or `compositionstart`).

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10795](https://github.com/moq-dev/moq/issues/10795)): ✅ fix
`EventOf` for optional DOM `on*?:` handlers.

Guidance:

- Root cause verified in `js/signals/src/index.ts:744-750`: `EventOf<T, K>`
  checks `T extends { [P in \`on${K}\`]: ((event: infer E) => unknown) | null }`,
  which fails for optional properties in `lib.dom.d.ts` (`ontouchstart?`,
  `ontouchmove?`, `ontouchend?`, `ontouchcancel?`, `ongamepadconnected?`, etc.)
  and falls back to generic `Event`.
- Guard with `` `on${K}` extends keyof T `` before extracting from
  `NonNullable<T[\`on${K}\`]>` (do not simply add `?` to the mapped type, which
  matches every target and infers `unknown` for non-existent event names like
  `"pong"` on `EventTarget`).
- Add `bun test` / type-level tests covering `"touchstart"` on
  `HTMLCanvasElement` (infers `TouchEvent`), a required handler like `"click"`
  (`PointerEvent` / `MouseEvent`), and an unknown event name on `EventTarget`
  (falls back to `Event`).
- Update `js/signals/api/index.api.md` via `just fix`.

Public API: TypeScript type narrowing on exported `EventOf<T, K>` (strictly
more specific for optional DOM handlers; update `js/signals/api/index.api.md`).
Wire: none.

## Closes

- [#10795](https://github.com/moq-dev/moq/issues/10795)
