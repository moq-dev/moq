# [L] Build all tsc and Vite JS packages with Bun.build dts emit

## Goal

Every `js/*` package currently built with `tsc` or Vite (the 10 `tsc -b` packages including private `@moq/e2ee`, plus `@moq/publish` and `@moq/watch`) and private-dependency declaration bundling (`js/common/bundled.ts`) build through one shared `js/common/build.ts` backed by Bun 1.5's `Bun.build({ dts: true })`, removing `tsc` (and the `typescript` devDependency) from `js/*` package builds and removing Vite from `@moq/watch` and `@moq/publish` library builds while preserving identical public declarations, `publint` cleanliness, CSP-safe worklet/libav assets, and consumer tree-shaking. Published `@moq/libav` has no TypeScript source or `tsc`/Vite build (it stages prebuilt Emscripten artifacts with a hand-written `index.d.ts`) and keeps its existing `js/libav/build.ts`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan`):
- Scope: ✅ migrate all 12 `tsc`/Vite `js/*` packages (`auth`, `clock`, `e2ee` [private], `hang`, `json`, `msf`, `net`, `qmux`, `room`, `signals`, `publish`, `watch`) plus `js/common/bundled.ts` onto one shared `Bun.build({ dts: true })` helper, dropping `tsc` from package builds and Vite from `watch`/`publish` library builds (`js/libav` keeps its bespoke `build.ts`) (rejected: migrating only the 10 `tsc -b` packages; keeping `tsc` until Bun adds `emitDeclarationOnly`).

Implementation guidance:
1. **Shared builder (`js/common/build.ts`)**:
   - Read each package's `exports` (and optional build options such as bundled private `@moq/*` workspace deps and `lazyMedia` checks) and invoke `Bun.build({ entrypoints, outdir: "dist", target: "browser" | "neutral", format: "esm", splitting: true, sourcemap: "linked", dts: true, external, metafile: true, define, plugins })`.
   - Keep published `@moq/*` and third-party dependencies (`dependencies`, `peerDependencies`, `optionalDependencies`) external; bundle only private workspace packages listed in `devDependencies` (matching `js/watch/vite.config.ts` and `js/publish/vite.config.ts`).
   - Stamp `src/version.ts` (`VERSION`) via `define` (or preserve `package.ts` verification) so published packages never ship `"dev"`.
   - Decide whether to expose or strip generated `*.aot.ts` files based on `publint` and package size; if kept, wire the `"aot"` export condition cleanly in `js/common/package.ts`.
2. **Plugins for `js/watch` and `js/publish` (replacing `vite.config.ts`)**:
   - Port `@moq/common/vite-plugin-worklet`'s build-time behavior into a `BunPlugin` (building on `bench/browser/build.ts`'s `worklet()` plugin): emit hosted `dist/assets/<name>.js` files AND keep the inlined `blob:` fallback behind a dynamic `?worklet-blob` chunk so code-splitting bundlers only fetch it when used. Keep `js/common/vite-plugin-worklet.ts` only for the Vite dev servers in `demo/*` and `test/*` (drop `js/common/vite-plugin-libav.ts` if nothing outside `watch`/`publish` and `test/worklet/matrix.ts` needs it, updating `matrix.ts` accordingly).
   - Port `?inline` / `?raw` CSS text loading into a `BunPlugin` (as in `bench/browser/build.ts`'s `text()` plugin, ensuring `media-captions/styles/*.css?inline` and local `index.css?inline` inline cleanly).
   - Copy `@moq/libav`'s `.wasm.` worker/wasm files into `dist/assets/` for packages depending on `@moq/libav`.
   - Port `js/publish/bundle.ts`'s `lazyMedia` assertion to inspect `result.metafile` (verifying `mediabunny` stays in a dynamic chunk and is never eagerly imported by `element`, `ui/element`, or `index`).
3. **Private-dep declarations (`js/common/bundled.ts`) & `js/common/package.ts`**:
   - Verify whether `Bun.build({ dts: true })` automatically emits reachable `.d.ts` files for bundled private workspace packages (`@moq/browser`, `@moq/ui`, `@moq/video`) into `dist/` without invoking `tsc`; simplify or retire `js/common/bundled.ts`'s `tsc` subprocess once verified (keeping `js/common/api.ts`'s `baseline` flow working against older `release` commits).
   - Remove `tsc -b tsconfig.build.json`, `vite build && tsc -p tsconfig.build.json`, `js/watch/vite.config.ts`, `js/publish/vite.config.ts`, and `js/*/package.json` `typescript` / `vite` devDependencies where no longer used (note `doc/.vitepress/api` and `js/common/api.ts` still depend on `typedoc`'s own TypeScript dependency).
4. **Verification gates (fail loud on regressions)**:
   - Every committed `js/*/api/*.api.md` report stays identical (verified by `bun js/common/api.ts check`).
   - All `test-dts/tsconfig.json` and `test-dts/tsconfig.nodenext.json` checks and `publint` pass across all 12 packages.
   - `just js worklet-matrix` passes (Vite, webpack, esbuild, and Bun consumers with and without strict CSP).
   - Measure build wall time and consumer tree-shaken bundle sizes before vs after (especially for `@moq/net` and `@moq/hang` switching from unbundled `tsc -b` to bundled `Bun.build({ splitting: true })`) and confirm no tree-shaking regression; if an upstream Bun 1.5 `dts` bug blocks a package, document the minimal repro under PR `## Waiting` rather than shipping broken declarations.

## Required

- [Upgrade Bun to 1.5 and enable incremental `bun check -i`](/quest/0.22.0/bun-1-5.md) - requires Bun 1.5's `dts: true` emit in `Bun.build()`

## Related

- [Typecheck remaining JS benches in check scripts](/quest/0.24/bun-check.md) - removes remaining non-build `tsc` references
