# Retire the JS protocol port on rust2-wasm

## Goal

Ship MoQ's Phase 1 browser protocol and model packages (`@moq/net`, `@moq/hang`, `@moq/json`, `@moq/msf`, `@moq/auth`, `@moq/stats`) from the Rust crates compiled to `wasm32-wasip1` via `kixel-ai/rust2`'s `quest/m0/web/` suite and `rust2-ffi` `web/` shared-`.wasm` crate family, wired to browser `WebTransport`, `WebSocket`, and `fetch` through `rust2-web-transport` (zero `wasm-bindgen`), and retire the hand-written JS protocol/model port (`js/{net,qmux,hang,json,msf,auth,stats}`) once browser and interop parity pass.

Non-goals: Phase 2 browser media/DOM/UI packages (`js/watch`, `js/publish`), which follow behind `kixel-ai/rust2`'s `quest/m1/web-media/`; retiring `js/clock` (`@moq/clock`, still depended on by `js/watch`, `js/publish`, `js/room`, `js/signals`, `js/video`, `js/browser`, and `js/common` until Phase 2); shipping `@moq/e2ee` (scheduled for deletion in [delete-e2ee](/quest/0.23/delete-e2ee.md)); reintroducing `wasm-bindgen` or `web-sys`; or shipping a hand-written JS `u64` type.

## Plan

Settled decisions carried forward from deleted `quest/parked/rs2ts-js.md`:

- Decided 2026-10-31 (maintainer): `moq`'s old `wasm-bindgen` support stays removed; `rust2-wasm` is the only WebAssembly route.
- Decided 2026-11-09 (maintainer): ✅ WASM ships, and TypeScript must beat it (leaving translation to plain TypeScript only for a crate where it measures better; rejected: JS-only staying the goal with WebAssembly only a baseline).
- Decided 2026-12-07 (maintainer): ✅ deleted `rs2ts-model-subset` and `safe-path` rather than regressing Rust hot-path performance (`kio::log`, inline `Path`) to fit `rust2-ts`; evaluate WASM-first or `#[cfg]`-split alternatives in `kixel-ai/rust2` instead.
- Decided 2026-11-21 (maintainer): ✅ no hand-written `u64` type for `@moq/net` (rejected: profiling `bigint`'s share first; a range-checked branded `bigint`; porting `rust2-ts`'s number-or-limbs `u64` by hand). `rust2`'s `u64` ships with the generated bindings.

Decided 2026-12-17 (maintainer, `kixel-ai/rust2` `quest/m0/web/README.md` and [moq-dev/moq#12466](https://github.com/moq-dev/moq/issues/12466), superseding the earlier three-way translation gate for Phase 1):

- ✅ Retire `moq`'s hand-written JS protocol/model port in Phase 1 via `rust2`'s `wasm32-wasip1` Web Platform suite (`rust2-web-host`, `rust2-web-streams`, `rust2-web-transport`) and `rust2-ffi` `web/` shared-`.wasm` crate family (one `.wasm` module backing per-crate npm entrypoints sharing one linear memory and handle space), with zero `wasm-bindgen` and zero `JsValue`/Reflection (rejected: keeping the hand-written JS protocol port; a temporary TS transport trait bridge in `moq`; a monolithic `@moq/wasm` with hand-written re-export wrappers; standalone `.wasm` per crate).
- ✅ Replace `quest/parked/rs2ts-js.md` with this `0.23` epic and split unblocked additive `wasm32-wasip1` crate preparation into [wasm32-wasip1-crate-prep](/quest/0.22.x/wasm32-wasip1-crate-prep.md) in `0.22.x` so `rust2`'s `quest/m0/web/moq-browser.md` gate can advance immediately.

Note on `moq-e2ee` and `js/clock`: [delete-e2ee](/quest/0.23/delete-e2ee.md) (decided 2026-12-10, maintainer) deletes `rs/moq-e2ee` and private `js/e2ee` in `0.23`, so `@moq/e2ee` is not ported or published here. `js/clock` (`@moq/clock`) stays in the workspace until remaining Phase 2 packages (`js/watch`, `js/publish`, `js/signals`, etc.) no longer depend on it.

## Required

- [Prepare Phase 1 moq crates for wasm32-wasip1](/quest/0.22.x/wasm32-wasip1-crate-prep.md) - Phase 1 Rust crates compile cleanly on `wasm32-wasip1` without `wasm-bindgen`

## Related

- [#12466](https://github.com/moq-dev/moq/issues/12466) - tracking issue for `rust2-wasm` browser cutover and JS protocol port retirement
- [Delete moq-e2ee, js/e2ee, and the E2EE draft](/quest/0.23/delete-e2ee.md) - removes `rs/moq-e2ee` and `js/e2ee` in `0.23`
- [Drop lite-01 through lite-04 in js/net](/quest/m4/js-drop-legacy-lite.md) - legacy hand-written `js/net` cleanup superseded once `js/net` retires
