# [S] Wrap exported Zod schemas in @moq/auth and @moq/hang behind opaque Schema types

## Goal

Every exported runtime validator in `@moq/auth` (`js/auth`) and `@moq/hang/catalog` (`js/hang`) is typed with an opaque `Schema<T>` (or `z.ZodMiniType<T>`) annotation instead of exposing raw inferred `ZodMiniObject<...>` / `ZodMiniPipe<...>` / `ZodMiniTransform<...>` AST types in `.d.ts` and `api/*.api.md`, eliminating 2,200+ lines of fragile internal Zod AST churn from public `.d.ts` files and `just api-diff` while preserving `.parse()` / `.safeParse()` / `z.infer<>` ergonomics for callers.

Non-goals: changing runtime JSON validation behavior, replacing Zod internally, or changing wire JSON formats.

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ wrap exported Zod schemas in `@moq/auth` and `@moq/hang/catalog` behind opaque `Schema<T>` types in `0.23.0` so internal Zod refactors (such as transforms, defaults, or `z.catch` reordering) stop breaking `.d.ts` signatures and producing massive `api-diff` noise (rejected: leaving raw inferred `ZodMini*` ASTs in public `.d.ts` declarations).

Steps:

1. **Define clean opaque schema annotations (`js/auth`, `js/hang`)**:
   - Audit every `*Schema` export in `js/auth/api/index.api.md` and `js/hang/api/*.api.md` (plus `js/stats` / `js/msf` if they leak raw `ZodMini*` ASTs).
   - Annotate exported schemas with a clean opaque `Schema<Output, Input = Output>` (or `z.ZodMiniType<Output, Input>`) interface that preserves `.parse`, `.safeParse`, and `z.infer<typeof FooSchema>` / explicit exported TypeScript types without leaking internal `ZodMiniObject<{ ... }>` field ASTs.
   - Where downstream callers compose extensions (such as `moq-agent` extending `Catalog.RootSchema` via `z.extend(...)` or a typed extension helper), provide an explicit documented extension helper (e.g. `Catalog.extend(...)` or `Catalog.RootSchemaWith(...)`) rather than requiring callers to reach into raw `ZodMiniObject` internals.
2. **Update API snapshots and verify**:
   - Regenerate `js/auth/api/*.api.md` and `js/hang/api/*.api.md` via `just js fix`, confirming the `.api.md` size drops dramatically and no raw `ZodMiniObject` / `ZodMiniPipe` internals leak.
   - Verify all workspace JS packages (`@moq/{auth,hang,watch,publish,room,msf,stats}`) and `js/common/smoke.ts` compile cleanly under `tsc --noEmit --skipLibCheck false`.
   - Mark the PR title with `!`, document the opaque schema type change under `## Impact`, and run `just check` and `just js smoke`.

Public API: breaking TypeScript type tightening on exported `*Schema` values in `@moq/auth` and `@moq/hang` (opaque `Schema<T>` instead of inferred raw `ZodMini*` ASTs). Wire: none.

## Related

- [Remove DOM-only globals from @moq/net and @moq/qmux .d.ts and declare npm engines](/quest/0.23/js-net-dom-free-dts-and-engines.md) - sibling `0.23` TypeScript declaration hygiene
