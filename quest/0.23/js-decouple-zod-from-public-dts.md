# [M] Decouple zod/mini and zod/v4/core types from @moq/auth, @moq/hang, and @moq/msf public .d.ts

## Goal

Eliminate all `zod/mini` and internal `zod/v4/core` type leaks from the published TypeScript declarations of `@moq/auth`, `@moq/hang`, and `@moq/msf` in `0.23` (`phase = "breaking"`), replacing Zod-inferred AST exports (`ZodMiniObject<...>`, `ZodMiniPipe<...>`, `$strict`, `$strip`, `$loose`, `$ZodTypeInternals`) with clean, stable TypeScript `interface`/`type` declarations and a documented, Zod-free schema/extension story, plus an automated `.d.ts` check in `js/common/package.ts` so third-party schema internals never re-enter published APIs.

Non-goals:
- Removing `zod` as an internal runtime validation implementation inside `@moq/auth`, `@moq/hang`, `@moq/msf`, or `@moq/room`.
- DOM-free `.d.ts` cleanup in `@moq/net` / `@moq/qmux` (tracked in [moq-dev/moq#14340](https://github.com/moq-dev/moq/pull/14340)).
- Changing catalog or JWT JSON wire formats.

## Plan

### Verified leak surface on `main`

Inspection of `js/*/api/*.api.md` shows **1,722 `ZodMini*` references** and internal `"zod/v4/core"` imports (`$strict`, `$strip`, `$loose`, `$ZodTypeInternals`) emitted directly into published `.d.ts` files while `zod` sits in `dependencies` (`"zod": "^4.6.7"`):
- `js/auth/api/index.api.md`: **832** `ZodMini*` occurrences + 23 `"zod/mini"` / `"zod/v4/core"` imports across exported `*Schema` constants (`AccessSchema`, `AlgorithmSchema`, `BytesSchema`, `ClaimsSchema`, `GrantSchema`, `KeyIdSchema`, `KeySchema`, `KeySetSchema`, `LinkSchema`, `OperationSchema`, `PeerSchema`, `PrefixListSchema`, `PublishSchema`, `RefusalDetailSchema`, `RefusalSchema`, etc.).
- `js/hang/api/catalog.api.md`: **477** `ZodMini*` occurrences + 23 `"zod/mini"` / `"zod/v4/core"` imports (`RootSchema`, `VideoSchema`, `VideoConfigSchema`, `AudioSchema`, `AudioConfigSchema`, `TextSchema`, `ThumbnailSchema`, `JsonSchema`, `BinarySchema`, `ContainerSchema`, `ProjectionSchema`, `ColorSchema`, `ClockSchema`, `IncludeSchema`, etc.).
- `js/hang/api/index.Stats.api.md`: **172** `ZodMini*` occurrences + 12 `"zod/*"` imports.
- `js/hang/api/index.Echo.api.md`: **93** `ZodMini*` occurrences + 13 `"zod/*"` imports.
- `js/hang/api/index.Report.api.md`: **2** `ZodMini*` occurrences + 1 `"zod/mini"` import.
- `js/msf/api/index.api.md`: **146** `ZodMini*` occurrences + 14 `"zod/mini"` / `"zod/v4/core"` imports (`CatalogSchema`, `TrackSchema`, `PackagingSchema`, `RoleSchema`).

### Semver impact and documented extension trade-off

1. **Semver-freeze violation**: Every internal validation edit (switching `z.strictObject` to `z.object`, adding `.check(...)`, splitting a `z.pipe` / `z.transform`, or upgrading/replacing Zod) alters the emitted `ZodMini*` type in `.d.ts` and becomes a TypeScript breaking change.
2. **Internal subpath fragility**: Consumers type-checking published `.d.ts` files depend directly on Zod's internal `"zod/v4/core"` symbols (`$ZodTypeInternals`, `$strip`, `$strict`, `$loose`). Any Zod v4 minor/patch that reshapes internal symbols, or any monorepo holding Zod v3 alongside `@moq/*` without strict isolation, breaks downstream compilation.
3. **Documented `z.extend(...)` extension path that options 1 and 2 replace**:
   - `doc/lib/js/hang.md:18` and `js/hang/src/catalog/root.ts:102` explicitly tell applications to extend `Catalog.RootSchema` via `z.extend(RootSchema, { ... })` for custom root sections (such as `com.example.scte35`), exercised by `js/hang/src/catalog/root.test.ts:76,323` and `js/hang/src/stats.test.ts:96` (`z.extend(Echo.SnapshotSchema, ...)`).
   - A bare `Schema<T>` with only `parse`/`safeParse` cannot be passed to `z.extend(...)`, so removing `ZodMiniObject` exports removes `z.extend(RootSchema, ...)` and `z.extend(Echo.SnapshotSchema, ...)` / `z.extend(Stats.SnapshotSchema, ...)`. Any Zod-free replacement MUST provide a first-class typed extension mechanism (for example, a composable `extend(sections)` method on `RootSchema` / `Echo.SnapshotSchema` / `Stats.SnapshotSchema` accepting `Record<string, Schema<unknown>>`, or generic `decode<Ext>(raw, ext?: Record<string, Schema<...>>)` / `Catalog.watch(broadcast, { extend })`) so app-defined sections keep full type safety without depending on Zod's AST.

### Implementation steps

1. **Author explicit TypeScript data types in `@moq/auth`, `@moq/hang`, and `@moq/msf`**:
   - Define explicit `export interface` / `export type` declarations for every public data model instead of `export type Foo = z.infer<typeof FooSchema>` (preserving exact property docs and branded types where intended).
   - Add compile-time bidirectional type-equality tests (`Expect<Equal<Foo, z.infer<typeof FooSchema>>>`) inside unit tests so the internal Zod schemas and hand-written public types can never drift.
2. **Apply the `## Waiting` decision for `*Schema` exports and catalog/snapshot extension**:
   - Under option 1, replace exported `ZodMini*` types with a small Zod-free `Schema<T>` interface (`parse` / `safeParse`, plus optional Standard Schema `~standard`) and add an explicit Zod-free extension helper (e.g., `Schema.extend(sections)` / `Catalog.extend(sections)` taking any `{ parse(v: unknown): V }` map for `RootSchema`, `Stats.SnapshotSchema`, and `Echo.SnapshotSchema`) so custom sections remain composable and typed across any validation library (including Zod v3/v4, Valibot, ArkType, or hand-written parsers).
   - Update workspace callers (`@moq/watch`, `@moq/publish`, `@moq/room`, `@moq/stats`, examples), rewrite the extension documentation in `doc/lib/js/hang.md:18` and `js/hang/src/catalog/root.ts:102`, and migrate the extension tests at `js/hang/src/catalog/root.test.ts:76,323` and `js/hang/src/stats.test.ts:96` to the replacement API.
3. **Add a `.d.ts` third-party leak check in `js/common/package.ts`**:
   - Under options 1 or 2, reject any emitted `.d.ts` file that imports `"zod/v4/core"` or `"zod/mini"` during packaging so internal validator ASTs cannot leak back into published declarations.
4. **Verify**:
   - Regenerate `.api.md` snapshots, verify zero `"zod/"` imports remain in `js/{auth,hang,msf}/api/*.api.md` (under options 1 or 2), document the breaking schema and `z.extend` migration in `MIGRATE.md`, mark the PR `!`, and run `just check` and `just api-diff`.

Public API: breaking in `0.23` across `@moq/auth`, `@moq/hang`, and `@moq/msf` (replaces leaked `ZodMini*` / `zod/v4/core` declaration types and `z.extend(...)` usage on `RootSchema` / `Stats.SnapshotSchema` / `Echo.SnapshotSchema` with plain TS interfaces and a Zod-free schema/extension API). Wire: none.

## Waiting

- Maintainer: Replacing the raw `ZodMini*` `*Schema` exports in `@moq/auth`, `@moq/hang`, and `@moq/msf` removes the documented `z.extend(RootSchema, ...)` / `z.extend(Echo.SnapshotSchema, ...)` / `z.extend(Stats.SnapshotSchema, ...)` extension path (`doc/lib/js/hang.md:18`, `js/hang/src/catalog/root.ts:102`, `root.test.ts:76,323`, `stats.test.ts:96`). Which `0.23` public schema and extension shape should we ship?
  1. Zod-free Schema<T> with composable extend helper + explicit TS types (Recommended) - export explicit hand-written `interface`/`type` definitions plus Zod-free `Schema<T>` (`parse` / `safeParse`, backed internally by Zod) with a typed `.extend(sections)` / `compose` helper accepting any `{ parse(v: unknown): V }` map for `RootSchema`, `Stats.SnapshotSchema`, and `Echo.SnapshotSchema`, updating `doc/lib/js/hang.md` and the extension tests; breaks `z.extend(RootSchema, ...)` callers in `0.23` in exchange for a validator-agnostic API.
  2. Hide all *Schema exports behind @internal + typed decode/watch extension argument - remove `*Schema` constants from the public surface and export explicit `interface`/`type` definitions plus `parse`/`decode`/`encode`/`watch` functions accepting an optional typed section parser map; breaks both `*Schema` and `z.extend(...)` callers in `0.23`.
  3. Keep raw ZodMini* exports + peerDependencies - keep `z.extend(RootSchema, ...)` and raw `ZodMini*` exports intact, move `zod` from `dependencies` to `peerDependencies`, and accept Zod v4 AST types as part of the public TypeScript contract.

## Related

- [Add ML-DSA algorithms to @moq/auth](/quest/0.23/auth-ml-dsa.md) - notes `@moq/auth` TypeScript union extensibility in `0.23`
- [Clean up 0.22 additive JS shims](/quest/0.23/js-022-additive-shims.md) - companion `0.23` JS API cleanup
- [Support exactOptionalPropertyTypes and skipLibCheck:false across all @moq/* declarations](/quest/0.23/js-exact-optional-property-types-compat.md) - companion `0.23` `.d.ts` compatibility work
- [Audit additive API changes for better breaking shapes](/quest/0.23/audit-api.md) - companion `0.23` API audit
