# [M] Complete Rattle cutover for hang streaming, moq-msf JSON/JS, and js/json

## Goal

Finish retiring all remaining hand-written Rust and TypeScript logic across `rs/hang`, `rs/moq-msf`, `js/msf`, and `js/json` (`@moq/json`):

1. Move `rs/hang`'s remaining non-catalog modules (`rs/hang/src/catalog/{consumer,json,root,ext}.rs`, `snapshot.rs`, `stats.rs`, `thumbnail.rs`, `echo.rs`, beyond [rattle-hang-catalog.md](/quest/0.24/rattle-hang-catalog.md)) into native Rattle (`rattle/hang_extras`) so `rs/hang` has zero hand-written Rust protocol logic.
2. Move `rs/moq-msf`'s remaining JSON, base64, codec-string, and CMAF-`moov` glue (left in Rust by Stage 1 [rattle-moq-msf.md](/quest/0.23.x/rattle-moq-msf.md)) into `rattle/moq_msf` and cut `js/msf` (`@moq/msf`) over via `snek js` (`mir2llvm` `wasm32`).
3. Cut `js/json` (`@moq/json`) over to `rattle/moq_json` (graduated in [rattle-moq-json-spike.md](/quest/0.23.x/rattle-moq-json-spike.md)) via `snek js` (`mir2llvm` `wasm32`), deleting the hand-written TypeScript JSON diff/merge/window mirror.

Non-goals: duplicating `rattle/playout_clock` ([rattle-playout-spike.md](/quest/0.23.x/rattle-playout-spike.md)); changing published `moq-hang-05`, MSF, or `moq-json` wire formats.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ complete the remaining `hang`, `moq-msf`, and `js/{json,msf}` cutovers in `0.24` so none of the catalog/JSON/metadata packages retain permanent Rust or TypeScript protocol mirrors (rejected: leaving JSON/base64 glue in Rust `moq-msf` and leaving `js/json` + `js/msf` as hand-maintained TypeScript mirrors).

### Steps

1. **`rattle/hang_extras`:** Move `rs/hang/src/catalog/{consumer,json,root,ext}.rs`, `snapshot.rs`, `stats.rs`, `thumbnail.rs`, and `echo.rs` into `#![never_panics]` `#![total]` native Rattle, emit via `rs/hang/build.rs` (`mir2rs` + `snek rs materialize`), and share with `js/hang` via `snek js` (shared container producer/consumer/legacy modules live in `rs/moq-mux` and are owned by [shared-container-and-catalog-core.md](/quest/0.24/rattle-mux/shared-container-and-catalog-core.md)).
2. **`rattle/moq_msf` full + `js/msf`:** Replace the Stage 1 Rust JSON/base64/codec/CMAF glue in `rs/moq-msf` with Rattle (building on `rattle/moq_json` and `kodecs-mp4`), cut `js/msf` over via `snek js` (`mir2llvm` `wasm32` + `"workerd"` export + ESM top-level `await load()`), and delete the hand-written TypeScript MSF mirror.
3. **`js/json` (`@moq/json`):** Wire `rattle/moq_json` into `js/json` via `snek js` (`mir2llvm` `wasm32`), verify all snapshot/merge-patch/window/strict-schema tests and gzipped bundle budgets, and delete the hand-written TypeScript `js/json` engine.
4. **Trust boundary & verification:** Document 64-bit MIR proven vs `mir2rs`/`snek js` tested boundaries across all three packages, upload MIR via `snek upload`, and run `snek prove --check`, `snek rs verify-package`, `just rs fast hang`, `just rs fast moq-msf`, `just js fast json`, `just js fast msf`, `just js fast hang`, and `just ci`.

Public API: potentially breaking ESM top-level `await` runtime requirement in `@moq/json` and `@moq/msf` in `0.24` if not already carrying it; no wire changes. Wire: none.

## Role

- advice - cross-language native Rattle `mir2rs` and `snek js` cutover

## Required

- [Graduate rattle/moq_json for rs/moq-json and close flat-block delta gap](/quest/0.23.x/rattle-moq-json-spike.md) - prerequisite `rattle/moq_json` crate for `js/json` and MSF JSON parsing
- [Graduate moq_msf from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-msf.md) - Stage 1 `rattle/moq_msf` graduation
- [Consolidate hang catalog validation and frame framing into single-source rattle/hang_catalog](/quest/0.24/rattle-hang-catalog.md) - `hang` catalog validation foundation and `rs/hang/build.rs` wiring

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
