# [XS] Fix published @moq/watch and @moq/publish .d.ts resolution under NodeNext

## Goal

Published TypeScript declarations for `@moq/watch` and `@moq/publish` resolve cleanly under `moduleResolution: "NodeNext"` (by using explicit relative `.ts` / `/index.ts` specifiers that `tsc` rewrites to `.js`, matching the rest of `js/*`), and `test-dts` verifies `NodeNext` resolution so the regression cannot return.

Non-goals: clean-consumer npm tarball install checks (left open in [moq-dev/moq#10248](https://github.com/moq-dev/moq/issues/10248)) or runtime API changes.

## Plan

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10262](https://github.com/moq-dev/moq/issues/10262)):
- ✅ Place in `m2` covering both `@moq/watch` and `@moq/publish` (rejected: `@moq/watch` only; leaving open past `0.22.0`): both packages emit extensionless relative specifiers in `dist/*.d.ts`, breaking `NodeNext` consumers on day one of `0.22.0`.

Implementation guidance:
- Audit every relative `import` / `export` specifier in `js/watch/src/`, `js/publish/src/`, and `js/ui/src/` (the packager bundles private `@moq/ui` declarations into both `@moq/watch/support/element` and `@moq/publish/support/element`, and `js/ui/src/index.ts` currently uses extensionless re-exports such as `./support`), and verify no other publishable `js/*` package emits extensionless relative specifiers in `dist/*.d.ts`. Add explicit `.ts` / `/index.ts` extensions so `rewriteRelativeImportExtensions` emits valid ESM `.js` specifiers.
- Add a `module: "NodeNext"` / `moduleResolution: "NodeNext"` check with `skipLibCheck: false` to `test-dts` importing `Player` and `@moq/watch/support/element` from `@moq/watch` and `Broadcast` and `@moq/publish/support/element` from `@moq/publish` against the built `dist/` declarations.

Public API: none (fixes broken published `.d.ts` resolution). Wire: none.

## Closes

- [#10262](https://github.com/moq-dev/moq/issues/10262)
