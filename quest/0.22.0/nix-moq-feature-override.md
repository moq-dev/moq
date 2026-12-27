# [S] Restore overridable Cargo features on Nix moq packages

## Goal

Overriding Cargo features on the Nix `moq` package (and underlying `mkCargo` derivations) via either `.override { features = ...; }` or `.overrideAttrs (old: { buildFeatures = ...; })` reaches both Cargo and `/nix-mbx/bin` (plus `jemalloc` hardening and feature-gated license files) from a single source of truth without changing stock defaults, so `moq-dev/bench#221` can drop its `buildPhase` workaround.

Boundaries and non-goals: keep stock default feature sets and default binary outputs unchanged (`[ "jemalloc" ]` for `moq`/`moq-relay`, `[ "jemalloc" "openh264" ]` for `moq-boy`, `[ "openh264" ]` for `libmoq`, `[]` for `moq-shaper`/`moq-bench`/`moq-gst`), do not reintroduce `crate2nix` or hidden feature coupling from before [#14253](https://github.com/moq-dev/moq/pull/14253), and do not add cold Nix Rust builds to PR CI (`quest context nix`).

## Plan

Decided 2026-12-27 (afk, /quest-afk): ✅ make `finalAttrs.buildFeatures` the single source of truth inside `mkCargo` (`nix/crates.nix`) and `nix/overlay.nix` (normalized/deduplicated with `lib.unique`), and expose `lib.makeOverridable` `{ features ? ... }` on `moq-cli` / `mkCargo` outputs so both `.override { features = ...; }` and `.overrideAttrs (old: { buildFeatures = ...; })` work without `.overrideAttrs` dropping `.override` (rejected: supporting only `.overrideAttrs` without restoring `.override { features = ...; }`, or duplicating `buildPhase` edits in downstream flakes).

### 1. Single source of truth in `nix/crates.nix`

- `nix/crates.nix:80-163` (`manifestDependencies` and `closure`) already retains all normal and build dependencies from workspace `Cargo.toml` manifests including `optional = true` entries, so `sourceFor root` and `lockFor root` already contain optional feature dependencies (such as `kodecs-h264-encode` and `openh264` for `moq-cli`).
- Convert `mkCargo`'s `rustPlatform.buildRustPackage { ... }` (`nix/crates.nix:310-440`) to the `finalAttrs:` form (`rustPlatform.buildRustPackage (finalAttrs: let effectiveFeatures = lib.unique (finalAttrs.buildFeatures or [ ]); in { ... })`) so every feature-dependent attribute reads `effectiveFeatures`:
  - `buildFeatures = features;` (initial default from `mkCargo` arguments).
  - `hardeningDisable = lib.optional (lib.elem "jemalloc" effectiveFeatures) "fortify";` (`nix/crates.nix:343`), so removing `jemalloc` re-enables fortify and adding `jemalloc` disables it.
  - `buildPhase` (`nix/crates.nix:381-403`): build `args+=(--features ...)` from `effectiveFeatures` (omitting `--features` when empty). Because `run_build` passes `"${args[@]}"` to both `/nix-mbx/bin` and `cargo`, both paths receive the exact normalized feature list and distinct feature sets get distinct mbx cache keys.

### 2. Preserve `.override { features = ...; }` and feature-gated licenses in `nix/overlay.nix`

- `nix/overlay.nix:28-53` wraps `crates.outputs.*` with `.overrideAttrs (...)`, which drops any inner `.override` from `mkCargo` unless preserved.
- Wrap `runtime` packages (or a small helper in `nix/overlay.nix`) with `lib.makeOverridable` accepting `{ features ? ... }` (forwarding `buildFeatures = features;`) and switch overlay `.overrideAttrs` calls to `(finalAttrs: prevAttrs: { ... })` so:
  - `packages.<system>.moq.override { features = [ "jemalloc" "kodecs-h264-encode" ]; }` works directly (matching `flake.nix:660`'s `moq = overlayPkgs.moq-cli;`),
  - `packages.<system>.moq.overrideAttrs (old: { buildFeatures = old.buildFeatures ++ [ "kodecs-h264-encode" ]; })` also updates `buildPhase`, `hardeningDisable`, and `postInstall`, and
  - `moq-cli`'s `postInstall` conditionally installs `LICENSE-OPENH264` when `lib.elem "openh264" (finalAttrs.buildFeatures or [ ])` (matching `moq-boy` and `libmoq`).

### 3. Verification

- Add a fast Nix evaluation regression check (modeled on `moq-dev/bench#221`, runnable in CI without a cold Rust build) verifying on `x86_64-linux` and `aarch64-linux`:
  - stock `moq` still passes `--features jemalloc`, disables `fortify`, and installs `LICENSE-OPUS` + `LICENSE-IJG` only;
  - `.override { features = [ "jemalloc" "kodecs-h264-encode" ]; }` and `.overrideAttrs (old: { buildFeatures = old.buildFeatures ++ [ "kodecs-h264-encode" ]; })` both emit `--features jemalloc,kodecs-h264-encode` into `buildPhase` (feeding both `/nix-mbx/bin` and `cargo`);
  - duplicate features deduplicate cleanly;
  - empty `features = [ ]` / `buildFeatures = [ ]` omits `--features` and drops `"fortify"` from `hardeningDisable`;
  - enabling `openh264` includes `LICENSE-OPENH264` in `postInstall`.
- Perform a real `nix build` of `moq.override { features = [ "jemalloc" "kodecs-h264-encode" ]; }` locally and verify the resulting binary carries the compiled software H.264 encoder (not just `nix eval` text), while confirming stock `moq` builds unchanged.
- Run `just gh test` and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14427](https://github.com/moq-dev/moq/issues/14427)
