# [L] Ship shared-.wasm crate family and retire the JS protocol port

## Goal

Ship MoQ's Phase 1 TypeScript/npm protocol and model packages (`@moq/net`, `@moq/hang`, `@moq/json`, `@moq/msf`, `@moq/auth`, `@moq/stats`) backed by one shared `.wasm` module via `rust2-ffi` `web/`, prove full parity across browsers and runtimes (`just test interop --all` and the browser suite), and retire the hand-written JS protocol/model port (`js/net`, `js/qmux`, `js/hang`, `js/json`, `js/msf`, `js/auth`, `js/stats`).

Non-goals: retiring Phase 2 browser media/DOM/UI packages (`js/watch`, `js/publish`), retiring `js/clock` (`@moq/clock`, which `js/watch`, `js/publish`, `js/room`, `js/signals`, `js/video`, `js/browser`, and `js/common` still depend on until Phase 2), shipping `@moq/e2ee` (scheduled for deletion in [delete-e2ee](/quest/0.22.0/delete-e2ee.md)), introducing `wasm-bindgen`, or shipping a hand-written JS `u64` type.

## Plan

Implementation:

1. **Adopt after `rust2`'s end-to-end browser gate:** verify `kixel-ai/rust2`'s `quest/m0/web/moq-browser.md` gate passed in headless Chromium and Firefox (WebTransport + WebSocket/QMux publish/subscribe, cross-package handle passing, `AbortSignal` cancellation, Web Streams adapters, reconnect/GOAWAY, `unload()` recovery, and shipped bytes / cold startup / frame throughput measurements beside hand-written `@moq/net`).
2. **Generate and publish the shared-`.wasm` crate family:**
   - Wire `rust2-ffi` `web/` generation to emit one shared `.wasm` module backing per-crate npm entrypoints (`@moq/net`, `@moq/hang`, `@moq/json`, `@moq/msf`, `@moq/auth`, `@moq/stats`) sharing one linear memory and handle space.
   - Pin the generation toolchain and verify reproducible package artifacts so normal JS contributors and consumers do not need the generator toolchain installed.
   - Preserve wire correctness across supported `moq-lite` and `moq-transport` versions, full-width 64-bit integer values (using `rust2`'s `u64`), explicit lifetime and cancellation behavior, and the existing public TypeScript interfaces where practical (proposing any necessary public API break separately and documenting consumer migration in `MIGRATE.md` and the PR's `## Impact` section).
3. **Migrate in-repo consumers and docs:**
   - Update `js/watch`, `js/publish`, demos, and interop/smoke harnesses to consume the generated packages while keeping `@moq/clock` (`js/clock`) intact for remaining Phase 2 packages; update API docs, package READMEs, and `MIGRATE.md` for loading, deployment, and regeneration.
   - Leave `rs/moq-e2ee` and private `js/e2ee` to [delete-e2ee](/quest/0.22.0/delete-e2ee.md) (do not port or publish `@moq/e2ee`).
4. **Verify parity and retire the hand-written JS port:**
   - Run the browser test suite (Chromium and Firefox), `just test interop --all`, and `just check` against the generated packages.
   - Delete the hand-written JS protocol/model implementations (`js/{net,qmux,hang,json,msf,auth,stats}`), preserving shared browser and interop tests and updating workspace configs (`package.json`, `sh/dispatch.sh`, size/release workflows).
   - In the same PR, delete every open quest that only edits those packages (such as [js-route-resume](/quest/0.24/js-route-resume.md)) and cut the JS half from those that also edit Rust (such as [connect-policy-state](/quest/0.24/connect-policy-state.md), [owed-walk-skipped-in](/quest/0.24/owed-walk-skipped-in.md), and [hot-path-waste](/quest/0.24/perf/hot-path-waste.md)). Find them with `git grep -lE 'js/(net|qmux|hang|json|msf|auth|stats)' quest/`.

Public API: `@moq/net`, `@moq/hang`, `@moq/json`, `@moq/msf`, `@moq/auth`, and `@moq/stats` move to the shared-`.wasm` generated bindings (preserving public TypeScript interfaces where practical; propose any necessary public API break separately and enumerate approved changes in `MIGRATE.md` and PR `## Impact`), and hand-written `@moq/qmux` retires (per [moq-dev/moq#12466](https://github.com/moq-dev/moq/issues/12466)). `@moq/clock` remains for Phase 2 packages. Wire: none.

## Waiting

- kixel-ai/rust2: `quest/m0/web/` ships `rust2-ffi` `web/` shared-`.wasm` crate family export (`crate-families.md`, `web-streams.md`, `trusted-utf8.md`) and completes the end-to-end `moq-browser.md` gate. Check that `quest/m0/web/crate-families.md` and `quest/m0/web/moq-browser.md` are deleted in `kixel-ai/rust2` and the comparison report exists.

## Required

- [Wire browser WebTransport, WebSocket, and fetch adapters onto rust2-web-transport](/quest/0.23/rust2-wasm/browser-transport-adapter.md) - supplies browser `WebTransport`, `WebSocket`/QMux, and `fetch`/reconnect dialing
- [Add moq-auth to the wasm32-wasip1 guard and Clippy check](/quest/0.23/rust2-wasm/moq-auth-wasi-guard.md) - ensures `moq-auth` compiles cleanly to `wasm32-wasip1` without `js-sys` before generating `@moq/auth`

## Closes

- [#12466](https://github.com/moq-dev/moq/issues/12466)

## Related

- [Delete moq-e2ee, js/e2ee, and the E2EE draft](/quest/0.22.0/delete-e2ee.md) - may remove `moq-e2ee` and `js/e2ee` before this cutover runs
- [Drop lite-01 through lite-04 in js/net](/quest/0.23/js-drop-legacy-lite.md) - superseded once hand-written `js/net` retires
