# [S] Propagate Rust baseline target features through crate2nix builds

## Goal

Nix-built x86_64 and aarch64 Rust binaries (`nix build .#moq-relay`, `.#moq`, `.#moq-bench`, and the `Dockerfile` release image) receive the Rust target's baseline target features in both `crate2nix` dependency evaluation and `buildRustCrate` (`CARGO_CFG_TARGET_FEATURE`), so `rind` builds its accelerated architecture backend (AES-GCM on hardware AES hosts) instead of its portable ChaCha20-Poly1305 fallback.

Non-goals: adding non-baseline CPU features (such as AVX2 or static `+aes`) that break portability across baseline x86_64/aarch64 hosts; adding a SIMD ChaCha20 backend inside `rind`.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10322](https://github.com/moq-dev/moq/issues/10322) and closing duplicate [moq-dev/moq#10283](https://github.com/moq-dev/moq/issues/10283)): ✅ land in `m2` before the `0.22.0` cut, since both `Dockerfile` (`nix build .#"${package}"`) and `.github/workflows/release-nix.yml` ship Nix-built `moq-relay` and `moq` binaries, and [perf-recheck](/quest/m3/release/perf-recheck.md) compares `main` against `release`.

Problem verified on `HEAD`:
- `nix/Cargo.nix:21` defaults `targetFeatures ? [ ]`, and `nix/Cargo.nix:42069-42070` activates `rind`'s `portable` backend when `sse2` (on `x86_64`) or `neon` (on `aarch64`) is absent from `targetFeatures`.
- `buildRustCrate` also leaves `CARGO_CFG_TARGET_FEATURE` unset, which `rind`'s `build.rs` reads, so `nix build .#moq-bench` / `.#moq-relay` emits `cargo::rustc-cfg=rind_backend="portable"`, reports no hardware AES, and negotiates portable ChaCha20-Poly1305 (~23% relay CPU instead of ~2.4% AES-GCM, measured in [moq-dev/moq#10283](https://github.com/moq-dev/moq/issues/10283)).

Steps:
- In `nix/crates.nix` (and `nix/Cargo.nix` invocation), supply each target platform's Rust baseline features (e.g. `fxsr`, `sse`, `sse2` for `x86_64-unknown-linux-gnu`; `neon` for `aarch64`, derived from or verified against `rustc --print cfg`) both to `Cargo.nix`'s `targetFeatures` parameter and to `buildRustCrate`'s `CARGO_CFG_TARGET_FEATURE` environment without injecting redundant `-C target-feature` flags if baseline already enables them (or verify `nix/Cargo.nix:64002` emits clean rustc flags).
- Verify with a check or test that `nix build .#moq-relay` / `.#moq-bench` on x86_64 Linux builds `rind` with `rind_backend="x86_64"` (not `"portable"`) and negotiates AES-GCM on an AES-NI host.
- Run `just rs cargo-nix --check` (and regenerate `nix/Cargo.nix` if needed).

Public API: none. Wire: none.

## Closes

- [#10322](https://github.com/moq-dev/moq/issues/10322)

## Related

- [Re-run release performance baseline](/quest/m3/release/perf-recheck.md) - measures Nix-built `moq-relay` / `moq-bench` ahead of the `0.22.0` cut
