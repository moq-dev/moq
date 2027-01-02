# [S] Adopt snek wasm32 +simd128 right-shift guard in generated Rust

## Goal

Bump `moq`'s synchronized `snek` pin (`snek.toml`, `flake.nix`/`flake.lock`, `.github/actions/snek/`) to the published `kixel-ai/snek` release carrying [kixel-ai/snek#910](https://github.com/kixel-ai/snek/pull/910) (for [kixel-ai/snek#887](https://github.com/kixel-ai/snek/issues/887)), sync every `snek rs emit` `build.rs` script with `snek/tests/consumer/build.rs`'s zero-build-dep std-only `mir2rs_wasm_simd128_lshr_ok` probe, rematerialize and verify (`snek rs materialize` + `snek rs verify-package`) every distributable `mir2rs` crate so `mir.rs` carries the `compile_error!` guard, and verify offline plain `wasm32` builds plus `+simd128` compile-error refusal with the `#887` diagnostic on `rustc 1.100.1`.

Non-goals: publishing `kixel-ai/snek` itself (tracked in `## Waiting`); migrating `release-rs.yml` from `release-plz` to `snek release` (tracked in [snek-release/pilot.md](/quest/0.23.x/snek-release/pilot.md)); public API or wire changes.

## Plan

Imported 2027-01-01 from [#15198](https://github.com/moq-dev/moq/issues/15198).

Decided 2027-01-01 (maintainer): place in `quest/0.23/` ahead of `0.23.0` publication so every `0.23.0` `crates.io` `mir2rs` package ships with the `kixel-ai/snek#910` `wasm32 +simd128` right-shift guard (rejected: deferring to `0.23.x` after publishing unguarded `0.23.0` `mir2rs` crates).

### Implementation steps

1. **Bump synchronized `snek` pin sites:**
   - Update `snek.toml` (`[upstream.snek]` pin and `[rattle]` hashes if pinned explicitly), `flake.nix:54` (`rattle2.url`) + `flake.lock`, and `.github/actions/snek/{install.sh,SHA256SUMS}` to the published post-`snek-v0.3.0` `kixel-ai/snek` release carrying `#910` (`e99137ba3b`), refreshing all 4 platform archive checksums (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`, `x86_64-windows`).
   - Verify `sh/rattle.sh` pin-consistency checks pass.
2. **Sync every `snek rs emit` `build.rs` with the std-only probe:**
   - Inventory every `snek rs emit` caller across the workspace: currently the 9 harness crates (`rattle/{bridge_cases,cache_cases,ietf_cases,lite07_cases,lite08_cases,live_cases,moq_host,parity,route_cases}/build.rs`), or the shared harness script if [bump-snek-v0-3-0.md](/quest/0.23/bump-snek-v0-3-0.md) consolidates them, plus any production `mir2rs` crate `build.rs` added by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) if already landed.
   - Sync each `build.rs` with `kixel-ai/snek`'s `snek/tests/consumer/build.rs`: emit `cargo::rustc-check-cfg=cfg(mir2rs_wasm_simd128_lshr_ok)` and run the std-only `rustc` probe with zero build dependencies, emitting `mir2rs_wasm_simd128_lshr_ok` only when the probe passes.
3. **Rematerialize and verify distributable `mir2rs` crates:**
   - Run `snek rs materialize <crate>` for every distributable `mir2rs` Rust crate so its materialized `mir.rs` carries `#910`'s `compile_error!` guard (a pin update alone does not protect packaged source).
   - Run `snek rs verify-package <crate>` on every distributable crate to confirm offline builds work with `snek` removed from `PATH`.
4. **Verify plain `wasm32`, `+simd128` refusal, and passing-compiler parity:**
   - Verify offline plain `wasm32` builds (`--target wasm32-wasip1` / `wasm32-unknown-unknown` without `+simd128`) succeed cleanly.
   - Verify building with `RUSTFLAGS="-C target-feature=+simd128"` on affected `rustc 1.100.1` fails closed with `#887`'s `compile_error!` diagnostic rather than silently miscompiling `u8`/`u16` right shifts.
   - On a compiler passing the probe (if available), verify wasm execution results match the recorded Rattle interpreter cases.
   - Run `just rattle`, `just rattle-rust`, `snek status`, `.github/actions/snek/install.sh` into a temporary directory, and `just ci`.

Public API: none. Wire: none.

## Waiting

- kixel-ai/snek: publish a release past snek-v0.3.0 carrying kixel-ai/snek#910 (e99137ba3b) with all 4 platform archives and SHA256SUMS; verify via `gh release list -R kixel-ai/snek`

## Required

- [Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records](/quest/0.23/bump-snek-v0-3-0.md) - establishes the `snek-v0.3.0` pin layout, kebab-case `snek.toml`, Windows `.zip` handling, and `rpkg` v3 records that this bump builds on

## Closes

- [#15198](https://github.com/moq-dev/moq/issues/15198)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - introduces distributable `mir2rs` production crates that must adopt the synced `build.rs` probe and rematerialized guard
- [Shadow-mode snek release pilot and config validation](/quest/0.23.x/snek-release/pilot.md) - runs `snek rs verify-package` over distributable `mir2rs` crates

## Hosts

- linux - `snek` proving, materialization, and `just rattle` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
