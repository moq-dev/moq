# [XS] Add moq-auth to the wasm32-wasip1 guard and Clippy check

## Goal

`moq-auth` passes the `wasm32-wasip1` dependency guard and library Clippy check in both its minimal (`--no-default-features`) and `async` (`--no-default-features --features async`) builds.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [#12796](https://github.com/moq-dev/moq/issues/12796)):

- ✅ Track as its own small quest (moved into `0.23/rust2-wasm` in the 2026-12-22 release audit while blocked on upstream `jsonwebtoken`, required by `retire-js-protocol-port`), rather than folding into the larger cutover quest (rejected: folding into `retire-js-protocol-port`).
- ✅ The maintainer will submit the upstream one-line PR to `Keats/jsonwebtoken` aligning the `js-sys` dependency's `wasm32` target condition with the clock code's, which already excludes WASI and Emscripten.

### Context

[moq-dev/moq#12760](https://github.com/moq-dev/moq/pull/12760) added the `wasm32-wasip1` guard for the other six Phase 1 browser crates (`qmux`, `moq-stats`, `moq-net`, `hang`, `moq-json`, `moq-msf`) in `sh/rs/select.sh:439` and `sh/rs/cross-lint.sh:60-81`, leaving `moq-auth` out because `jsonwebtoken` (`Cargo.toml:114`, `rs/moq-auth/Cargo.toml:44`, resolved to `12.0.0` in `Cargo.lock:3496-3510`) pulls `js-sys` unconditionally on `wasm32`, which trips `sh/rs/cross-lint.sh`'s browser-binding exclusion check.

### Steps

1. Once a `jsonwebtoken` release excluding `target_os = "wasi"` from its `js-sys` dependency ships on crates.io, bump `jsonwebtoken` in `Cargo.toml` / `Cargo.lock` (refreshing `rs/workspace-hack/Cargo.toml` via `cargo hakari generate` and `rs/Cargo.nix` via `just rs cargo-nix` as needed).
2. Add `moq-auth` to the `wasm=(...)` crate list in `sh/rs/select.sh:439` and include `moq-auth` in the `modes+=(async)` case in `sh/rs/cross-lint.sh:66-69`.
3. Fix any `wasm32-wasip1` Clippy or dependency issues in `rs/moq-auth` under both `--no-default-features` and `--no-default-features --features async`.
4. Verify `sh/rs/cross-lint.sh --wasm moq-auth` and `just ci` pass.

Public API: none. Wire: none.

## Waiting

- Keats/jsonwebtoken: a `jsonwebtoken` release on crates.io whose `js-sys` target dependency excludes `target_os = "wasi"` (`12.0.0`, released 2026-11-13, is the latest and still pulls `js-sys` on `wasm32-wasip1`). Check with `cargo info jsonwebtoken` (or crates.io / `Keats/jsonwebtoken` releases) and verify `cargo tree --locked --target wasm32-wasip1 --manifest-path rs/moq-auth/Cargo.toml --no-default-features -e normal` contains no `js-sys` or `wasm-bindgen` after updating.

## Closes

- [#12796](https://github.com/moq-dev/moq/issues/12796)

## Related

- [Retire the JS protocol port on rust2-wasm](/quest/0.23/rust2-wasm/README.md) - `0.23` browser cutover consuming `wasm32-wasip1` `moq-auth`
