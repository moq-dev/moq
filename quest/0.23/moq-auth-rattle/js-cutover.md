# [L] Graduate @moq/auth (js/auth) authorization core to snek js

## Goal

`@moq/auth` (`js/auth`) executes every authorization decision (`Claims.authorize`/`validate`, `Scope.allows`/`validate`, `Grant` validation, path/prefix/pattern/root/tier/token-id/refusal-detail/link/rate rules) from `rattle/moq_auth` compiled via `snek js`, while keeping WebCrypto/`jose` signing and verification, HTTP/Zod contract schemas (`RequestSchema`, `GrantSchema`, `RefusalSchema`), and JSON parsing hand-written; published `@moq/auth` npm tarballs ship compiled JS/TS output needing no `snek` or Rattle tooling.

Non-goals: graduating `js/net` or other JS packages in `0.23`, or gating JS cutover on a bundle-size comparison.

## Plan

Decided 2026-12-25 (maintainer, [#13782](https://github.com/moq-dev/moq/issues/13782), [#13783](https://github.com/moq-dev/moq/issues/13783)):
- ✅ Retire `rust2-wasm` and commit in `0.23` to graduating `auth` only to `rattle2` (rejected: replacing all JS protocol packages with `snek js` now; keeping `rust2-wasm` for `js/auth`).
- ✅ Accept the 107.8 kB gzipped JS auth bundle unconditionally, with no bundle-size gate before JS cutover (rejected: gating JS cutover on a size comparison before cutting over).

Note (2026-12-26): `kixel-ai/rattle2` deleted `mir2js` / `snek js` in `b5e988b06` in favor of WasmGC (`quest/m14/web-cores.md`, merged in `kixel-ai/rattle2#484` on 2026-12-26 as a comparison report with no package published yet). The `snek js` / plain-JS steps and 107.8 kB JS bundle acceptance below reflect that retired backend and still need to be re-planned (covering `.wasm` packaging, instantiation, browser support, and bundle size) for the WasmGC web backend (see `## Waiting`).

Steps:
- **Wire `snek js` generation into `js/auth` build and npm packaging:**
  - Emit `rattle/moq_auth`'s generated TypeScript via `snek js` into a `.gitignore`d directory (`js/auth/src/generated/`) invoked by `js/auth/package.json` (`build`, `check`, `test`), `sh/dispatch.sh`, and `.github/workflows/release-js.yml`.
  - Ensure `js/auth`'s `build` (`tsc -b tsconfig.build.json && bun ../common/package.ts`) compiles the generated code into `dist/` so published `@moq/auth` npm tarballs contain plain JS and `.d.ts` files with zero runtime or install dependency on `snek` or Rattle.
- **Route `@moq/auth` authorization decisions through the generated Rattle core:**
  - Replace duplicated hand-written decision/validation logic in `js/auth/src/{claims,contract,path,wire}.ts` with calls into the generated `moq_auth` `decide::*` exports (`Claims.authorize`/`validate`, `Scope.allows`/`validate`, `Grant.validate`, `Fields.read`, `check_prefix`, `check_root`, `check_signable`, `check_tier`, `check_token_id`, `check_detail`, `check_rate`, `refused_root`, `read_pattern`/`write_pattern`, `parse_link`/`read_link`, and timestamp bounds).
  - Keep WebCrypto/`jose` key generation, JWK parsing, and JWT signing/verification (`js/auth/src/{key,set,algorithm,json}.ts`) plus the Zod/JSON HTTP request/grant/refusal schemas (`js/auth/src/contract.ts`) hand-written, delegating their policy/validation checks to the generated core.
  - Honor the settled resolution of [moq-dev/moq#13835](https://github.com/moq-dev/moq/issues/13835) (`GrantSchema` expiry check vs `Grant::validate(wall)`) and follow whatever Preserve every literal mount key in JS grants settles (keeping Zod's current behavior if unanswered or retired).
  - Refresh `js/auth/api/index.api.md` and document any breaking `0.23` TypeScript API changes in `js/auth/MIGRATE.md` (marking the PR title `!` if `just api-diff js` reports a break).
- **Verify parity, packaging, and trust boundary:**
  - Migrate any unique JS-side regression vectors from `kixel-ai/rattle2`'s `parity/js/compare.ts` into `js/auth`'s permanent tests so nothing is lost when `rattle2` deletes `parity/`.
  - Run `just js check`, `just js test` (including `corpus.test.ts` and `interop.test.ts`), `just test interop --all`, and `just ci`.
  - Run a `just js release` dry-run (`DRY_RUN=true`) and verify an unpacked `@moq/auth` npm tarball imports and passes smoke tests with `snek` removed from `PATH`.
  - Document in `js/auth/README.md` and `doc/lib/js/auth.md` that Rattle proves the MIR (64-bit `core`/`alloc`), while `mir2js` (or the selected `rattle2` web backend), the JS runtime, and downstream tests are tested only.
  - Merging this quest closes [#13783](https://github.com/moq-dev/moq/issues/13783), signaling `kixel-ai/rattle2`'s `quest/m14/retire-moq-auth.md` that both Rust and JS cutovers have landed.

Public API: check via `just api-diff js` (mark PR title `!` and update `js/auth/MIGRATE.md` if any public TypeScript export or schema breaks). Wire: none.

## Waiting

- Maintainer: `kixel-ai/rattle2#484` (`quest/m14/web-cores.md`) has now landed on `rattle2` `main`; re-plan this quest's build, `.wasm` packaging/instantiation, and browser-support steps for the WasmGC web backend (replacing the retired `snek js` / plain-JS steps above) and re-confirm the 2026-12-25 bundle-size acceptance.
- kixel-ai/rattle2: web backend packaging and caller-ready TypeScript wrappers for `moq_auth` (`kixel-ai/rattle2#484` merged `quest/m14/web-cores.md` on 2026-12-26 with the WasmGC comparison report, but no package is published yet and `snek-v0.2.0` has not shipped). Check that the pinned `snek` release (`snek-v0.2.0` or later) emits caller-ready WasmGC `moq_auth` web/TS output.

## Required

- [Graduate rs/moq-auth authorization core to native Rattle](/quest/0.23/moq-auth-rattle/rs-cutover.md) - moves `rattle/moq_auth` into `moq` and reconciles it with all `0.23` Rust auth changes
- [Widen @moq/auth RefusalSchema and emit limit on outcomes.json in 0.23](/quest/0.23/auth-limit-refusal-023.md) - settles `0.23` `@moq/auth` `RefusalSchema` before JS cutover

## Closes

- [#13783](https://github.com/moq-dev/moq/issues/13783)

## Related

- [GrantSchema in @moq/auth accepts already-expired grants](https://github.com/moq-dev/moq/issues/13835) - verified Rust/JS divergence on grant expiry validation
- [Add embedded to the @moq/auth Transport union](/quest/0.23/auth-embedded-transport.md) - sibling `0.23` `@moq/auth` `TransportSchema` quest
- [Grants stop spelling prefixes as subtree patterns](/quest/0.23/grant-alias-delete.md) - modifies `wire.ts` / `rattle/moq_auth` `wire.rt`
