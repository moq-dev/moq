# [M] Consolidate private @moq/browser, @moq/ui, and @moq/video into @moq/browser and share one realm WebGPU device

## Goal

Collapse the three private browser-support workspace packages (`js/browser`, `js/ui`, `js/video`) into one private `@moq/browser` package with clean tree-shakeable subpath exports, simplifying `js/watch` and `js/publish` bundling while fixing the dual-bundled WebGPU device split when an application imports both `@moq/watch` and `@moq/publish`. Zero public npm API changes.

Non-goals:

- Publishing `@moq/browser` to npm (keeping it private avoids adding a new semver-frozen public package in `0.22.x`).
- Replacing Vite/`tsc` builds with `Bun.build` (tracked in [Migrate JS builds to Bun.build](/quest/0.24/js-bun-build-dts.md)).

## Plan

Decided (JS structural simplification audit): ✅ keep `@moq/browser` private and fold `js/ui` and `js/video` into it as subpaths (`@moq/browser/ui`, `@moq/browser/ui/dom`, `@moq/browser/ui/stats.css`, `@moq/browser/video`, `@moq/browser/video/webgpu`), sharing only the realm `GPUDevice` probe map (`WeakMap<GPU, Promise<GPUDevice | string>>`) via `globalThis[Symbol.for("@moq/browser/webgpu.device.v1")]` while keeping `pipelines` module-local (rejected: sharing the internal `Pipeline` struct across versions, which creates a cross-version ABI hazard if two differently versioned `@moq/watch` and `@moq/publish` bundles disagree on shader uniforms or struct fields; publishing a new public `@moq/browser` package, which increases release/semver surface; keeping three separate private packages, which duplicates `tsc` builds in `js/common/bundled.ts`, `package.json` workspaces, and Vite `BUNDLED` lists).

### Verified baseline

- Three tiny private workspace packages exist solely to be bundled into both `@moq/watch` and `@moq/publish`:
  - `js/watch/vite.config.ts:7` and `js/publish/vite.config.ts:8` both declare `const BUNDLED = ["@moq/browser", "@moq/ui", "@moq/video"]`, and `js/common/bundled.ts` spawns a separate `tsc` build per bundled package.
  - Root `package.json:52,57` registers `js/video` and `js/ui` as separate workspaces; external repo consumers are only `demo/boy` (`@moq/ui/dom`), `test/video` (`@moq/video`), and `test/interop/clients/js/{encoded-preview/main.ts,ui-dom.browser.ts}`.
- `js/browser/src/libav.ts:12` uses `Symbol.for("@moq/browser/libav")` on `globalThis` so dual-bundled copies inside `@moq/watch` and `@moq/publish` share one polyfill state per realm.
- By contrast, `js/video/src/webgpu.ts:56-59` comments `"One device per realm"` yet stores `shared = new WeakMap<GPU, Promise<GPUDevice | string>>()` at module scope. Any app loading both `@moq/watch` and `@moq/publish` (such as `@moq/room`, `demo/web`, or `hang.live`) bundles two separate copies of `webgpu.ts` and opens two independent `GPUDevice` instances in the same realm, violating the single-device-per-realm invariant `webgpu.ts` relies on to avoid Chrome macOS GPU process crashes.

### Implementation

1. **Move `js/ui` and `js/video` into `js/browser` under clean subpaths**:
   - Move `js/ui/src/*` into `js/browser/src/ui/*` and `js/video/src/*` into `js/browser/src/video/*` (preserving `js/video/bench/` as `js/browser/bench/` and retaining its `bench/tsconfig.json` check in `js/browser/package.json`).
   - Expose subpaths in `js/browser/package.json` with `"sideEffects": false`:
     - `.`: `./src/index.ts`
     - `./ui`: `./src/ui/index.ts`
     - `./ui/dom`: `./src/ui/dom.ts`
     - `./ui/stats.css`: `./src/ui/stats.css`
     - `./video`: `./src/video/index.ts`
     - `./video/webgpu`: `./src/video/webgpu.ts` (enabling direct dynamic import for [Lazy-load WebGPU/Player pipelines](/quest/0.22.x/watch-lazy-subpaths.md))
   - Ensure `./ui*` and `./video*` subpaths have zero transitive imports into `libav.ts` or `@moq/hang`, so `demo/boy`, `test/video`, and audio-only consumers pull nothing extra.
2. **Make WebGPU device caching realm-shared across bundles (keeping pipelines version-local)**:
   - In `js/browser/src/video/webgpu.ts`, store only the `shared` `WeakMap<GPU, Promise<GPUDevice | string>>` on `globalThis[Symbol.for("@moq/browser/webgpu.device.v1")]` (matching `js/browser/src/libav.ts:12`). Keep `pipelines = new WeakMap<GPUDevice, Pipeline>()` module-local so separately versioned `@moq/watch` and `@moq/publish` bundles share the standard browser `GPUDevice` without coupling their internal WGSL shader or `Pipeline` object shapes across versions.
   - Add a unit test importing two independent module instances (or evaluating two copies) verifying both share one `GPUDevice` probe/instance per `GPU` while each compiles its own pipeline cleanly.
3. **Update workspace consumers and delete `js/ui` and `js/video`**:
   - Rewrite `@moq/ui*` and `@moq/video` imports to `@moq/browser/ui*` and `@moq/browser/video` across `js/watch`, `js/publish`, `demo/boy`, `test/video`, `test/interop/clients/js/encoded-preview/main.ts`, and `test/interop/clients/js/ui-dom.browser.ts`.
   - Collapse `BUNDLED` in `js/watch/vite.config.ts:7` and `js/publish/vite.config.ts:8` to `["@moq/browser"]`, remove `@moq/ui` and `@moq/video` from `js/watch/package.json`, `js/publish/package.json`, `demo/boy/package.json`, `test/video/package.json`, and root `package.json` workspaces, and delete `js/ui/` and `js/video/`.
   - Update path references in `js/common/no-double-cast.allow:65`, `test/interop/run.sh:31`, `doc/setup/repository.md:28`, and `doc/lib/snippets/ts.txt:90`.
4. **Verify**:
   - Confirm `sh/api-diff` reports zero public API changes across `@moq/watch` and `@moq/publish`.
   - Add a quick import-graph check verifying `@moq/browser/ui/dom` and `@moq/browser/video` do not reach `libav.ts` or `@moq/hang`.
   - Run `just js check`, `just test video` (if Chromium available, otherwise note in validation), `just biome`, and `just ci`.

Public API: none (private workspace packages only). Wire: none.

## Related

- [Lazy-load WebGPU/Player pipelines and add tree-shakeable @moq/watch subpaths](/quest/0.22.x/watch-lazy-subpaths.md) - dynamically imports the `./video/webgpu` subpath
- [Migrate JS builds to Bun.build with dts generation](/quest/0.24/js-bun-build-dts.md) - simplifies downstream packaging after fewer private packages remain
