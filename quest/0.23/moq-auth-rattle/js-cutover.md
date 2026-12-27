# [L] Graduate @moq/auth (js/auth) authorization core to WasmGC via snek js

## Goal

`@moq/auth` (`js/auth`) executes every authorization decision (`Claims.authorize`/`validate`, `Scope.allows`/`validate`, `Grant` validation, path/prefix/pattern/root/tier/token-id/refusal-detail/link/rate rules) from `rattle/moq_auth` compiled via `snek js` (`mir2wasmgc` WasmGC backend) and loaded with ESM top-level `await load()`, keeping WebCrypto/`jose` signing and verification, HTTP/Zod contract schemas (`RequestSchema`, `GrantSchema`, `RefusalSchema`), and JSON parsing hand-written; published `@moq/auth` npm tarballs bundle the compiled WasmGC module, descriptor, and JS/TS bindings needing no `snek` or Rattle tooling.

Non-goals: graduating `js/net` or other JS packages in `0.23`, gating JS cutover on a bundle-size comparison, or breaking `@moq/auth`'s synchronous public API with an explicit `init()` ceremony.

## Plan

Decided 2026-12-25 (maintainer, [#13782](https://github.com/moq-dev/moq/issues/13782), [#13783](https://github.com/moq-dev/moq/issues/13783)):
- ✅ Retire `rust2-wasm` and commit in `0.23` to graduating `auth` only to `rattle2` (rejected: replacing all JS protocol packages with `snek js` now; keeping `rust2-wasm` for `js/auth`).
- ✅ Accept the 107.8 kB gzipped JS auth bundle unconditionally, with no bundle-size gate before JS cutover (rejected: gating JS cutover on a size comparison before cutting over).

Decided 2026-12-27 (maintainer, `/quest-plan` audit of `Maintainer:` waits, following `kixel-ai/rattle2#430` and `#484` replacing retired `mir2js` with `mir2wasmgc`):
- ✅ Cut `@moq/auth` over to `rattle2`'s WasmGC web backend (`snek js` / `mir2wasmgc`, ~54.9 kB gzipped Wasm - half the 107.8 kB plain-JS bundle accepted on 2026-12-25) using ESM top-level `await load()` so `Claims`/`Scope`/`Grant` preserve their synchronous public API with zero `init()` ceremony, requiring WasmGC runtimes (Chrome 119+, Firefox 120+, Safari 18.2+, Node 22+, Bun) and ESM top-level await support (rejected: breaking sync callers with an explicit async `init()`/`instantiate()` entrypoint; dropping `js-cutover.md` and keeping `@moq/auth` hand-written).

Steps:
- **Wire WasmGC `snek js` generation and `.wasm` packaging into `js/auth`:**
  - Emit `rattle/moq_auth`'s WasmGC package (`index.wasm`, `index.json`, `index.mjs`, `shared.mjs`, `index.d.ts`, `index.d.mts`) via `snek js moq_auth --out js/auth/src/generated` into a `.gitignore`d directory invoked by `js/auth/package.json` (`build`, `check`, `test`), `sh/dispatch.sh`, and `.github/workflows/release-js.yml`.
  - Add `rattle/moq_auth/` to the `js` and `js_test` patterns in `sh/dispatch.d/js.sh` and to the `js-check` and `js-test` `inputs` in `quest.toml`, so a core-only change runs `@moq/auth`'s checks and never reuses a stale cached pass.
  - Ensure `js/auth`'s `build` (`tsc -b tsconfig.build.json && bun ../common/package.ts`) copies the generated `index.wasm`, `index.json`, `index.mjs`, `shared.mjs`, and `.d.mts` files beside the compiled JS in `dist/` (and includes them in published package files) so `@moq/auth` npm tarballs are self-contained with zero runtime or install dependency on `snek` or Rattle.
  - Instantiate the generated module once at module load using ESM top-level `await load()`, where `js/auth`'s own `load()` passes the Wasm bytes and descriptor text, embedded in a JS module at build time, to `instantiate()` from `generated/index.mjs`. The generated `load()` finds its files through `import.meta.url`, which breaks once a bundler such as esbuild inlines `@moq/auth` into a server. Keep all synchronous `Claims`, `Scope`, and `Grant` methods unchanged for callers.
  - Support the documented Cloudflare Workers / `workerd` target (`doc/lib/js/auth.md:13`), where compiling Wasm from fetched bytes is blocked: add a `"workerd"` conditional export in `js/auth/package.json` `exports` that statically imports `index.wasm` as a `WebAssembly.Module` and `index.json` as text (requiring upstream `mir2wasmgc/web.mjs` `instantiate()` to accept a pre-compiled `WebAssembly.Module` - currently line 32 destructures `{ instance }` assuming `BufferSource` - or wrapping `WebAssembly.instantiate(wasmModule)` in the Worker entrypoint) while keeping the exact same synchronous public API via top-level `await`.
- **Route `@moq/auth` authorization decisions through the generated WasmGC core:**
  - Replace duplicated hand-written decision/validation logic in `js/auth/src/{claims,contract,path,wire}.ts` with calls into the generated `api.moq_auth.*` exports (`Claims.authorize`/`validate`, `Scope.allows`/`validate`, `Grant.validate`, `Fields.read`, `check_prefix`, `check_root`, `check_signable`, `check_tier`, `check_token_id`, `check_detail`, `check_rate`, `refused_root`, `read_pattern`/`write_pattern`, `parse_link`/`read_link`, and timestamp bounds), disposing/releasing handles cleanly and keeping linear-memory views valid across calls.
  - Reconcile the parity gaps recorded in `kixel-ai/rattle2#484` (`docs/mir2wasmgc.md`): honor the settled resolution of [moq-dev/moq#13835](https://github.com/moq-dev/moq/issues/13835) (`GrantSchema` expiry check vs `Grant::validate(wall)`), align list-limit checking and legacy `/**` pattern handling with [grant-alias-delete](/quest/0.23/grant-alias-delete.md), pass full `Access` fields (including bitrate caps and hidden exclusions, not a flat grant subset), and keep WebCrypto/`jose` signing/verification (`js/auth/src/{key,set,algorithm,json}.ts`) plus Zod HTTP schemas (`js/auth/src/contract.ts`) hand-written while delegating their policy/validation checks to the generated core.
  - Refresh `js/auth/api/index.api.md` and document the WasmGC runtime requirement (Chrome 119+, Firefox 120+, Safari 18.2+, Node 22+, Bun, Cloudflare Workers/`workerd`; ESM top-level await) plus any breaking `0.23` TypeScript API changes in `js/auth/MIGRATE.md` (marking the PR title `!`).
- **Verify parity, packaging, and trust boundary:**
  - Migrate any unique JS-side regression vectors from `kixel-ai/rattle2`'s `parity/js/compare.ts` into `js/auth`'s permanent tests so nothing is lost when `rattle2` deletes `parity/`.
  - Run `just js check`, `just js test` (including `corpus.test.ts` and `interop.test.ts`), `just test interop --all`, and `just ci`.
  - Run a `just js release` dry-run (`DRY_RUN=true`) and verify an unpacked `@moq/auth` npm tarball imports and passes smoke tests under Node, Bun, a Node server bundled by esbuild into a directory without the package, Chromium, and Cloudflare Workers (`workerd` / static-module-import check) with `snek` removed from `PATH`.
  - Document in `js/auth/README.md` and `doc/lib/js/auth.md` the WasmGC minimum runtime versions and that Rattle proves the MIR (64-bit `core`/`alloc`), while `mir2wasmgc`, Binaryen, the generated glue, WasmGC/JS runtimes, and downstream tests are tested only.
  - Merging this quest closes [#13783](https://github.com/moq-dev/moq/issues/13783), signaling `kixel-ai/rattle2`'s `quest/m14/retire-moq-auth.md` that both Rust and JS cutovers have landed.

Public API: breaking runtime requirement (WasmGC + ESM top-level await); check TypeScript exports via `just api-diff js` (mark PR title `!` and update `js/auth/MIGRATE.md`). Wire: none.

## Waiting

- kixel-ai/rattle2: `snek-v0.2.0` ships the WasmGC `snek js` backend emitting caller-ready `moq_auth` web/TS output (`index.wasm`, `index.json`, `index.mjs`, `shared.mjs`, `index.d.ts`, `index.d.mts`). Check that the pinned `snek` release (`snek-v0.2.0` or later) compiles `rattle/moq_auth` via `snek js`.

## Required

- [Graduate rs/moq-auth authorization core to native Rattle](/quest/0.23/moq-auth-rattle/rs-cutover.md) - moves `rattle/moq_auth` into `moq` and reconciles it with all `0.23` Rust auth changes
- [Widen @moq/auth RefusalSchema and emit limit on outcomes.json in 0.23](/quest/0.23/auth-limit-refusal-023.md) - settles `0.23` `@moq/auth` `RefusalSchema` before JS cutover

## Closes

- [#13783](https://github.com/moq-dev/moq/issues/13783)

## Related

- [GrantSchema in @moq/auth accepts already-expired grants](https://github.com/moq-dev/moq/issues/13835) - verified Rust/JS divergence on grant expiry validation
- [Add embedded to the @moq/auth Transport union](/quest/0.23/auth-embedded-transport.md) - sibling `0.23` `@moq/auth` `TransportSchema` quest
- [Grants stop spelling prefixes as subtree patterns](/quest/0.23/grant-alias-delete.md) - modifies `wire.ts` / `rattle/moq_auth` `wire.rt`
