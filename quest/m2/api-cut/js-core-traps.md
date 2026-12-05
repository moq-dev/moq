# [M] Fix JS core library traps in @moq/signals, @moq/qmux, @moq/auth, and @moq/json

## Goal

Fix silent runtime footguns, browser DOM type leaks, and unnecessary runtime/peer dependencies across `@moq/signals`, `@moq/qmux`, `@moq/auth`, and `@moq/json` before `0.22.0` freezes their public TypeScript APIs.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut, amended during review of [moq-dev/moq#10678](https://github.com/moq-dev/moq/pull/10678)): ✅ land the JS core library traps and cuts below in `m2`, while keeping `@moq/auth`'s legacy `/**` write alias for rolling upgrades (per [grant-alias-delete](/quest/m4/grant-alias-delete.md)), keeping `@moq/clock`'s `until()` root export (per `BREAKING.md` `#9969`), keeping `Effect.getAll`'s documented truthy gate (relied on by `enabled === false` guards in `js/publish` and `js/watch`), and avoiding a new `@moq/signals/dom` subpath (per `#9956`) by using minimal structural interfaces instead of `lib.dom` types (rejected: breaking `0.22` rolling-upgrade auth grants; moving `@moq/clock` `until()` to `@moq/clock/test`; narrowing `Effect.getAll` to `!= null`; reintroducing `@moq/signals/dom`; deferring all to `m3`).

Scope:

1. **`@moq/signals` (`js/signals/src/index.ts`):**
   - Fix `Effect.race(...values)` vs standalone `race([p1, p2])` mismatch (currently `await effect.race([p1, p2])` compiles and resolves synchronously to `[p1, p2]` without awaiting): align both signatures on one unambiguous shape.
   - Rename `Effect.subscribe(sig, fn)` to `Effect.watch(sig, fn)` so it matches its run-immediately-and-on-change semantics instead of contradicting `Getter.subscribe`.
   - Keep `Effect.getAll`'s documented truthy semantics (`!value`, used by `enabled === false` guards such as `js/publish/src/broadcast.ts:462`).
   - Constrain `Once<T extends {} | null>` so `undefined` cannot break its unset sentinel.
   - Replace browser DOM types (`HTMLElement`, `Window`, `SVGElement`, etc.) on `Effect.event` and `Effect.animate` with minimal structural interfaces (without adding a `@moq/signals/dom` subpath) so Node/Bun TypeScript builds without `"lib": ["dom"]` compile cleanly.
2. **`@moq/qmux` (`js/qmux`):**
   - Remove browser DOM type leaks (`WebTransport*`) from the root `.d.ts` so Node/Bun builds without `"lib": ["dom"]`.
   - Align `bigint` vs `number` types in `SessionOptions`.
3. **`@moq/auth` (`js/auth`):**
   - Drop `bin.moq-auth` and its runtime `commander` dependency from `js/auth/package.json`.
   - Keep `GrantSchema`/`ScopeSchema`'s temporary `/**` write transform intact for `0.22.0` rolling upgrades with pre-`0.22` relays; its removal stays in [grant-alias-delete](/quest/m4/grant-alias-delete.md) for `0.23.0`.
4. **`@moq/json` (`js/json`):**
   - Cut empty `Finished` interfaces in `snapshot`/`stream`/`window` producers (sync with cutting `moq_json::stream::Pending` in Rust).
   - Align `Consumer.next()` concurrent-call behavior across `Snapshot`, `Stream`, and `Window` (currently queues in `Snapshot` vs throws in `Stream`/`Window`).
   - Accept a structural `{ parse(v: unknown): T }` validator instead of requiring `zod` directly, and drop the `zod` peerDependency from `js/json/package.json`.

Regenerate `api/index.api.md` for every touched JS package and verify a TypeScript `tsc --noEmit` check without `"lib": ["dom"]` against `@moq/signals` and `@moq/qmux` root exports.

Public API: breaking in `@moq/signals`, `@moq/qmux`, `@moq/auth`, and `@moq/json` (list every migration in `## Impact`). Wire: none.
