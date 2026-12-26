# [M] Support exactOptionalPropertyTypes and skipLibCheck:false across all @moq/* declarations

## Goal

Make all 12 published `@moq/*` packages (`@moq/clock`, `@moq/signals`, `@moq/qmux`, `@moq/net`, `@moq/json`, `@moq/auth`, `@moq/hang`, `@moq/msf`, `@moq/publish`, `@moq/watch`, `@moq/room`, `@moq/libav`) compile cleanly and ergonomically in external TypeScript projects using `"strict": true`, `"exactOptionalPropertyTypes": true`, `"noUncheckedIndexedAccess": true`, and `"skipLibCheck": false`, backed by an automated strict `test-dts` matrix in `0.23` (`phase = "breaking"`).

Non-goals:
- Removing DOM-only global types (`WebTransport`, `ReadableStream`, etc.) from `@moq/net` / `@moq/qmux` `.d.ts` (already tracked in [moq-dev/moq#14340](https://github.com/moq-dev/moq/pull/14340)).
- Weakening `sh/api-diff/breaks.awk` to ignore optional-property type changes during `phase = "additive"` (the API report intentionally distinguishes `x?: T` from `x?: T | undefined` at `js/common/api.ts:184-199`, and widening an output/readonly property to `| undefined` can break strict callers, so this lands cleanly in `0.23`).

## Plan

### Verified root causes on `main`

1. **Workspace tsconfig hides `exactOptionalPropertyTypes` and library-declaration errors**:
   - `js/tsconfig.json:21` sets `"exactOptionalPropertyTypes": false` and `js/tsconfig.json:36` sets `"skipLibCheck": true`.
   - None of the existing `test-dts` configs (`js/net/test-dts/tsconfig.json`, `js/publish/test-dts/tsconfig.json`, `js/watch/test-dts/tsconfig.json`) override `exactOptionalPropertyTypes` or `skipLibCheck`, so strict consumer failures go undetected in CI.
2. **395+ optional properties in hand-written `@moq/*` interfaces omit `| undefined`**:
   - Across `js/*/api/*.api.md`, hand-written option/props/config types omit `| undefined` (`@moq/net`: 159 without vs 7 with; `@moq/publish`: 52 vs 15; `@moq/hang`: 46 vs 146; `@moq/qmux`: 36 vs 1; `@moq/watch`: 23 vs 2; `@moq/room`: 23 vs 11; `@moq/json`: 17 vs 0; `@moq/signals`: 12 vs 0; `@moq/clock`: 8 vs 0; `@moq/auth`: 6 vs 278).
   - Meanwhile, Zod-inferred types in `@moq/hang` and `@moq/auth` emit `?: T | undefined`, creating direct clashes when a strict consumer passes parsed catalog fields into `@moq/publish` / `@moq/watch` / `@moq/net` options.
   - `@moq/signals`'s core mapped type `export type Inputs<I extends SignalMap> = { [K in keyof I]?: GetterInit<GetterType<I[K]>> }` (`js/signals/api/index.api.md:70`) omits `| undefined` for every non-nullable signal property, causing `new Player({ enabled: opts.enabled, mode: opts.mode })` or `new Broadcast({ name, flip: cfg.flip })` to fail with TS2375 under `exactOptionalPropertyTypes: true`.
   - Even internal cross-package code currently relies on `exactOptionalPropertyTypes: false`: e.g., `js/net/src/connection/connect.ts:650` forwards `idleTimeout: props.websocket?.idleTimeout` (`Duration | null | undefined`) into `@moq/qmux`'s `Config.idleTimeout?: Duration | null`.
3. **Why this lands in `0.23` (`phase = "breaking"`)**:
   - `js/common/api.ts:184-199` preserves `| undefined` on optional properties in `.api.md`, and `sh/api-diff/breaks.awk` flags any changed interface/type-literal property line as breaking (only function/method/constructor parameter widenings are paired in `pair_extensions`). Landing in `0.23` lets us align input options, `Inputs<I>`, and any output/interface mismatches cleanly in one pass without poking a hole in `breaks.awk`.

### Implementation steps

1. **Add strict consumer `test-dts` harnesses for all published `@moq/*` packages**:
   - Extend `js/{net,publish,watch}/test-dts/` and add strict consumer type tests covering all 12 published packages compiled with `"strict": true`, `"exactOptionalPropertyTypes": true`, `"noUncheckedIndexedAccess": true`, and `"skipLibCheck": false` (wired into each package's `build` / `check` script).
   - Include realistic call-site forwarding tests: passing `T | undefined` variables into `Connection.connect`, `new Connection`, `new Qmux.Session`, `new Watch.Player`, `new Watch.Broadcast`, `new Publish.Broadcast`, `new Room.Room`, `Catalog` builders, and `Auth` functions.
2. **Add `| undefined` to optional input/props/options/config properties**:
   - Update `Inputs<I>` in `js/signals/src/index.ts` to `{ [K in keyof I]?: GetterInit<GetterType<I[K]>> | undefined }` (widening input acceptance; verify runtime constructors treat explicit `undefined` identically to omitted keys, using `??` / `!== undefined`).
   - Annotate optional input/options/config/props fields across `@moq/net` (`ConnectProps`, `WebSocketProps`, `WebTransportProps`, `AcceptProps`, `Announce.Options`, `Track.*`, etc.), `@moq/qmux` (`SessionOptions`, `Config`, `AcceptOptions`, `CloseInfo`, `SendStreamOptions`), `@moq/clock`, `@moq/json`, `@moq/hang`, `@moq/msf`, `@moq/auth`, `@moq/publish`, `@moq/watch`, and `@moq/room` with `| undefined` wherever `undefined` is accepted at runtime.
   - Audit and fix any `.d.ts` declaration errors revealed by `skipLibCheck: false` + `exactOptionalPropertyTypes: true` (such as `extends`/`implements` mismatches or private-type references in bundled declarations).
3. **Verify**:
   - Regenerate `.api.md` snapshots, note any output-property `| undefined` adjustments in `MIGRATE.md`, mark the PR `!` (note `@moq/qmux` off-minor bump if its optional properties change), and confirm `just check`, `just api-diff`, and all strict `test-dts` suites pass.

Public API: breaking in `0.23` across `@moq/*` declarations (updates optional properties and `Inputs<I>` to explicitly include `| undefined` for `exactOptionalPropertyTypes: true` compatibility). Wire: none.

## Waiting

- Maintainer: Should `"exactOptionalPropertyTypes": true` stay scoped to consumer `test-dts` verification (keeping `js/tsconfig.json` at `false`), or be enabled workspace-wide in `js/tsconfig.json`?
  1. Enforce in test-dts only (Recommended) - enforce `"exactOptionalPropertyTypes": true` and `"skipLibCheck": false` in the `test-dts` consumer configs for all published packages while keeping `js/tsconfig.json` at `false`, avoiding noisy internal refactors while guaranteeing consumer compatibility.
  2. Enable workspace-wide - enable `"exactOptionalPropertyTypes": true` directly in `js/tsconfig.json` across the entire `js/` workspace in one pass.

## Related

- [Clean up 0.22 additive JS shims](/quest/0.23/js-022-additive-shims.md) - removes temporary optional markers on `0.22` JS shims in `0.23`
- [Decouple zod/mini and zod/v4/core types from @moq/auth, @moq/hang, and @moq/msf public .d.ts](/quest/0.23/js-decouple-zod-from-public-dts.md) - companion `0.23` `.d.ts` stability cleanup
