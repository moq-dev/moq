# [S] Build Nix host crates at opt-level 0 and keep target crates bitcode-only

## Goal

Split build-script and proc-macro dependencies in `nix/crates.nix` into unoptimized host-only derivations (`opt-level=0`, `codegenUnits=16`) so every non-root target dependency compiles bitcode-only (`-C linker-plugin-lto`), closing the ~17% compile-instruction gap between crate2nix and Cargo on release builds.

## Plan

`kixel-ai/rust2`'s `just bench-nix` measured crate2nix release builds (`moq-relay` and `moq-cli`, at `1a0f186`) at 14,154 vs 12,085 billion retired instructions (+17% overall; +15% clean, +26% second-package). The root cause is in `nix/crates.nix`: `hostKeys` computes the workspace-wide closure of all build-script dependencies and proc macros (185 of 288 crates in `moq-relay`'s closure) and excludes all of them from `-C linker-plugin-lto`, compiling every non-proc-macro member at `opt-level=3` with `codegenUnits = 1`.

Implementation:
1. **Use crate2nix's host/target split directly:** `rs/Cargo.nix`'s `mkBuiltByPackageIdByPkgs` already recurses into `pkgs.buildPackages` for `buildDependencies` and `procMacro` crates while using `pkgs` for normal `dependencies`. `nix/crates.nix` currently ignores the `pkgs` argument in `buildRustCrateForPkgs = _: profile { ... }`.
2. Pass a tagged `pkgs` / `buildPackages` attrset (with `buildPackages` fixed-pointed so transitive host dependencies stay tagged) into `rs/Cargo.nix`, and inspect the host tag inside `buildRustCrateForPkgs`:
   - Host derivations (`isHost`): compile at `opt-level=0` with `codegenUnits = 16` (matching `nix/crates.nix`'s existing proc-macro setting) and no `-C linker-plugin-lto`.
   - Target derivations (`!isHost`): compile every non-root dependency with `-C linker-plugin-lto` whenever the root links with LTO (`rootTypes == null || libLto`), and delete `hostKeys`.
3. Verify that shared target and host derivations still deduplicate across roots (`moq-relay`, `moq-cli`, `moq-gst`, etc.), that `deps` (`linkFarm`) collects both target and host dependency closures cleanly, and that `moq-gst`'s `cdylib`/`rlib` build (where `libLto == false`) still builds without LTO bitcode issues.
4. Measure before and after with `kixel-ai/rust2`'s `just bench-nix` (bumping its `moq` pin to this PR's parent commit, then to this PR, so numbers compare on identical pins) and report retired instructions across all scenarios in the PR body.
5. Verify with `quest gate just ci origin/main` and build the Nix release packages (`moq-relay`, `moq-cli`, `moq-gst`) locally.

## Closes

- [#11415](https://github.com/moq-dev/moq/issues/11415)
