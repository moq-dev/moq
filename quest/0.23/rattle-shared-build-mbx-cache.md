# [S] Cache Rattle harnesses' shared build logic across checkouts in mbx

## Goal

Enable cross-checkout `mbx` caching for the 9 standalone unpublished Rattle harnesses' shared build logic without `mbx[warning]: ... absolute path has no stable cache mapping` (`UnmappedAbsolutePath`) warnings while keeping one single source of freshness logic. Move `rattle/build.rs` into a tiny unpublished shared path build-dependency crate (e.g. `rattle/harness-build/`, `publish = false`, zero external dependencies) invoked by 1-line `build.rs` files inside each harness, update dispatch/task selectors and standalone locks, and prove empirically on two clean checkouts with clean target directories that cross-checkout hits work and edits to the shared helper or watched inputs invalidate all affected harnesses.

Non-goals: duplicating freshness logic across 9 `build.rs` files; relaxing `snek` stale-MIR checks or weakening `mbx` cache-key correctness with unsafe path aliases; changing public APIs or wire formats.

## Plan

Imported 2027-01-01 from [#15227](https://github.com/moq-dev/moq/issues/15227).

### Context and root cause

Open PR [#15179](https://github.com/moq-dev/moq/pull/15179) ([bump-snek-v0-3-0.md](/quest/0.23/bump-snek-v0-3-0.md), prerequisite) adds a shared `rattle/build.rs` referenced via `build = "../build.rs"` in all 9 standalone unpublished Rattle harness workspaces (`rattle/{bridge_cases,cache_cases,ietf_cases,lite07_cases,lite08_cases,live_cases,moq_host,parity,route_cases}/Cargo.toml`, matching `[land.generated]` in `quest.toml:35-43` and `sh/rattle-rust.sh:36`).

On `mbx 2.6.0` (and upstream `jdx/mr-boxington` `v2.7.2` `crates/mbx/src/rustc.rs`), `build = "../build.rs"` places the build script source above both `${workspace}` and `${package}`, emitting `UnmappedAbsolutePath` warnings (`mbx[warning]: prediction was not restored / result was not stored: absolute path has no stable cache mapping: <checkout>/rattle/build.rs`) and skipping cross-checkout caching. By contrast, `mbx` natively maps out-of-workspace path dependencies via `${package}` (`CARGO_MANIFEST_DIR`), following the existing `rattle/test-support/Cargo.toml` unpublished helper-crate pattern.

### Implementation steps

1. **Audit the build script's full input/output contract for cache correctness:**
   - Inventory every file, path, and environment variable read or emitted by `rattle/build.rs` (`env::current_dir()`, `OUT_DIR`, `OPT_LEVEL`, `PATH` and the resolved `snek` binary path, `XDG_CACHE_HOME`, `SNEK_ALLOW_MATERIALIZED`, `../../snek.toml`, `mir/`, `mir/sources.sha256`, `mir/rpkg.sha256`, sibling `../<crate>` directories, and `src/generated/`).
   - Confirm the moved helper continues to resolve harness-relative paths against the calling harness's manifest/working directory and emits no checkout-absolute paths into generated artifacts so cross-checkout cache hits cannot return stale or cross-workspace results.
2. **Extract a shared path build-dependency crate (`rattle/harness-build/`):**
   - Create `rattle/harness-build/Cargo.toml` (`publish = false`, zero external dependencies, matching `rattle/test-support/Cargo.toml`) and move `rattle/build.rs`'s freshness and `snek rs emit` logic into `rattle/harness-build/src/lib.rs`, then delete `rattle/build.rs`.
   - In all 9 harness manifests (`rattle/{bridge_cases,cache_cases,ietf_cases,lite07_cases,lite08_cases,live_cases,moq_host,parity,route_cases}/Cargo.toml`), replace `build = "../build.rs"` with `[build-dependencies] rattle-harness-build = { path = "../harness-build" }` and add a 1-line `rattle/<harness>/build.rs` invoking the shared helper.
3. **Update dispatch, task selectors, and standalone locks:**
   - Update `sh/dispatch.d/rattle.sh` (`rattle_full` and `check_rattle_miri` to track `rattle/harness-build/` in place of `rattle/build.rs`), `sh/dispatch-query.test.py`, `sh/quest-tasks.test.py`, and `quest.toml` (`[tests.rattle_miri_*]` `inputs`), and check `sh/rs/select.sh` / `sh/rs/select.test.py` if any standalone build-script rule applies.
   - Regenerate all 9 standalone `rattle/*/Cargo.lock` files with `just rs standalone-locks` and verify `just rs standalone-locks --check`.
4. **Verify cross-checkout caching and invalidation empirically:**
   - Using two clean checkouts at different filesystem roots with clean target directories, run both `cargo check --offline --locked --manifest-path rattle/bridge_cases/Cargo.toml` and `just rattle-rust` and confirm:
     - (a) zero `mbx[warning]: ... no stable cache mapping` lines appear,
     - (b) the second checkout gets `mbx` cache hits for both `rattle-harness-build` and the 9 harnesses with matching output hashes, and
     - (c) editing `rattle/harness-build/src/lib.rs` (as well as editing a watched transitive input such as `snek.toml` or a dependency under `rattle/<dep>/`) invalidates and rebuilds all affected harnesses.
   - **Fallback on build-script execution caching:** if `mbx` compiles and caches `rattle-harness-build` and each `build.rs` cleanly without `UnmappedAbsolutePath` warnings, yet still refuses cross-checkout reuse of build-script *execution* because of `cargo::rerun-if-changed=../../snek.toml` / `../<crate>` on `mbx 2.6.0`, verify against `mbx >= 2.6.1`/`2.7.2` (`jdx/mr-boxington#1395`). If a distinct upstream limitation remains that cannot be solved without sacrificing cache correctness, keep the clean helper-crate compile caching (never add an unsafe path remap), record the measured boundary in `## Validation`, and file a follow-up upstream `jdx/mr-boxington` issue.
   - Run `just rattle`, `just rattle-rust`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Required

- [Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records](/quest/0.23/bump-snek-v0-3-0.md) - introduces the shared `rattle/build.rs` across the 9 standalone harnesses

## Closes

- [#15227](https://github.com/moq-dev/moq/issues/15227)

## Related

- [Cached cross-target Rust builds load the host proc macros they were built against](/quest/parked/mbx-cross-proc-macro.md) - sibling `mbx` cross-checkout caching issue
- [Cache Cargo aliases in mbx when .cargo/config.toml has include](/quest/parked/mbx-alias-include-cache.md) - sibling `mbx` caching quest
