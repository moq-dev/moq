# [M] Fix JS core library traps in @moq/signals, @moq/qmux, @moq/auth, @moq/clock, and @moq/json

## Goal

Fix silent runtime footguns, browser DOM type leaks, and unnecessary runtime/peer dependencies across `@moq/signals`, `@moq/qmux`, `@moq/auth`, `@moq/clock`, and `@moq/json` before `0.22.0` freezes their public TypeScript APIs.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ land all JS core library traps and cuts in `m2` (rejected: `@moq/signals` only; deferring to `m3`).

Scope:

1. **`@moq/signals` (`js/signals/src/index.ts`):**
   - Fix `Effect.race(...values)` vs standalone `race([p1, p2])` mismatch (currently `await effect.race([p1, p2])` compiles and resolves synchronously to `[p1, p2]` without awaiting): align both signatures on one unambiguous shape.
   - Rename `Effect.subscribe(sig, fn)` to `Effect.watch(sig, fn)` so it matches its run-immediately-and-on-change semantics instead of contradicting `Getter.subscribe`.
   - Fix `Effect.getAll` checking `!value` (which silently drops valid `0`, `false`, and `""`): narrow to `!= null` (or remove if unused).
   - Constrain `Once<T extends {} | null>` so `undefined` cannot break its unset sentinel.
   - Move browser DOM helpers (`Effect.event`, `Effect.animate`, referencing `HTMLElement`/`Window`/`SVGElement`) out of the root entrypoint (for example into `@moq/signals/dom` or an explicit DOM subpath) so Node/Bun TypeScript builds without `"lib": ["dom"]` compile cleanly.
2. **`@moq/qmux` (`js/qmux`):**
   - Remove browser DOM type leaks (`WebTransport*`) from the root `.d.ts` so Node/Bun builds without `"lib": ["dom"]`.
   - Align `bigint` vs `number` types in `SessionOptions`.
3. **`@moq/auth` (`js/auth`):**
   - Drop `bin.moq-auth` and its runtime `commander` dependency from `js/auth/package.json`.
   - Stop mutating parsed `Grant` objects in memory with legacy `/**` wildcards (`claims.ts:75`, `contract.ts:285`).
4. **`@moq/clock` (`js/clock`):**
   - Move the polling retry helper (`until`, `Wait`, `Unsettled`) out of the root entrypoint into `@moq/clock/test` (keeping root pure clock/duration/instant types).
5. **`@moq/json` (`js/json`):**
   - Cut empty `Finished` interfaces in `snapshot`/`stream`/`window` producers (sync with cutting `moq_json::stream::Pending` in Rust).
   - Align `Consumer.next()` concurrent-call behavior across `Snapshot`, `Stream`, and `Window` (currently queues in `Snapshot` vs throws in `Stream`/`Window`).
   - Accept a structural `{ parse(v: unknown): T }` validator instead of requiring `zod` directly, and drop the `zod` peerDependency from `js/json/package.json`.

Regenerate `api/index.api.md` for every touched JS package and verify a TypeScript `tsc --noEmit` check without `"lib": ["dom"]` against `@moq/signals` and `@moq/qmux` root exports.

Public API: breaking in `@moq/signals`, `@moq/qmux`, `@moq/auth`, `@moq/clock`, and `@moq/json` (list every migration in `## Impact`). Wire: none.
