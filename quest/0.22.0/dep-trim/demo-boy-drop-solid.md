# [M] Replace Solid and Babel in demo/boy with @moq/signals and Web Components

## Goal

`demo/boy` replaces `solid-js` and `vite-plugin-solid` with `@moq/signals` and
vanilla Web Components (matching `js/ui`, `js/watch`, `js/publish`, `demo/web`, and
`demo/carla/web`), removing 104 exclusive npm packages (13.2% of `bun.lock`), including
the entire Babel 7 compiler tree and the Solid 2 upgrade blocker, while preserving the
`<moq-boy>` custom element interface (`@moq/boy/element`, `prop:url`, `prefix-game`,
`prefix-viewer`) consumed by `moq.dev` and inherited by future `demo/cade`.

Non-goals: rewriting `rs/moq-boy` onto libretro (tracked in `/quest/0.24/cade/libretro.md`)
or redesigning `demo/boy`'s visual layout.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ migrate `demo/boy`
off `solid-js` + `vite-plugin-solid` now so `bun.lock` drops 104 Babel/Solid packages
immediately and `demo/cade` inherits a framework-free UI (rejected: waiting to fold
into `quest/0.24/cade`; keeping Solid).

Downstream check: `moq.dev/src/components/boy.tsx` only executes
`import "@moq/boy/element"` and renders
`<moq-boy prop:url={url} prefix-game="boy" prefix-viewer="viewer/boy" />`, so
keeping the custom element tag, attributes, and `url` property preserves 100%
compatibility with `moq.dev`.

Implementation:

1. Port `demo/boy/src/ui/` (~586 lines: `Controls.tsx`, `GameCard.tsx`,
   `StatsPanel.tsx`, `context.tsx`, `element.tsx`, `solid.ts`) to vanilla TypeScript
   DOM + `@moq/signals` `Effect` subscriptions inside the existing `<moq-boy>`
   custom element, keeping all existing CSS files under `demo/boy/src/ui/styles/`
   and interactive controls/keyboard/gamepad bindings intact.
2. Delete `demo/boy/src/ui/solid.ts`, `demo/boy/src/ui/solid.test.ts`, and
   `vite-plugin-solid` from `demo/boy/vite.config.ts`. Remove `solid-js` and
   `vite-plugin-solid` from `demo/boy/package.json:20,28` and JSX compiler options
   from `demo/boy/tsconfig.json`.
3. Regenerate `bun.lock` (`bun install`), verifying `vite-plugin-solid`, `solid-js`,
   `solid-refresh`, `babel-preset-solid`, `@babel/core`, `@babel/traverse`,
   `@babel/generator`, `@babel/template`, and the duplicate `@babel/*@7.x` packages
   drop from `bun.lock`. Update `quest/0.24/audit-deps.md` to drop the stale
   Solid 2 / `vite-plugin-solid` 3 note.
4. Run `demo/boy` unit tests (`bun test`), build (`bun run build`), typecheck
   (`bun run check`), and `just ci`.

Public API: none (`demo/boy` is private; `<moq-boy>` custom element surface stays
identical for `moq.dev`). Wire: none.

## Related

- [moq-cade runs NES games for several teams through libretro](/quest/0.24/cade/libretro.md) - inherits the framework-free frontend when renaming `demo/boy` to `demo/cade`
- [Audit dependencies](/quest/0.24/audit-deps.md) - removes the Solid 2 hold note
