# [M] Layered Nix devShells and workspace-hack diet

## Goal

Split `flake.nix` into layered `devShells` (`.#rs`, `.#js`, `.#ffi`, keeping `.#default` complete for local developers) so hosted CI jobs and focused agent tasks evaluate and download only the toolchain slice they use instead of ~160 store paths, and audit `rs/workspace-hack/Cargo.toml` so heavy third-party feature unifications stop bloating isolated leaf-crate builds.

Non-goals: breaking `nix develop` (`.#default` stays a full union of all layers); changing merge-queue runner policy or replacing Cargo/`mbx`.

## Plan

Baseline (2026-11-28 audit of `flake.nix`, `rs/workspace-hack/Cargo.toml`, and `.config/hakari.toml`):

- `flake.nix`'s default `devShell` bundles ~160 store paths (~10 KiB `PATH`), pulling Playwright browsers, Qt6, JDK/Gradle, Go, Dart, OpenTofu, Ruby/`kramdown-rfc`/`xml2rfc`, and GStreamer into every workflow that enters `nix develop`, even JS-only, Rust-only, or docs-only jobs. (`flake.nix` already sets the precedent with `.#obs`, `.#verus`, and `benchmark-site`.)
- `rs/workspace-hack/Cargo.toml` unifies heavy third-party features (such as `object_store` cloud backends, `cudarc`, `windows` Win32 features, and `[build-dependencies]`) across every workspace member, enlarging compile graphs for small leaf crates.

Approach:

1. **Layered `devShells` in `flake.nix`**:
   - Define composable layer lists (`base`, `rs`, `js`, `ffi`, `drafts`, `infra`) and export `devShells.{rs, js, ffi, default}`, where `default` is the exact union of all layers (zero change for developers running `nix develop` or `direnv`).
   - Update hosted workflows in `.github/workflows/` that only touch one ecosystem (e.g., JS-only, Rust-only, docs/drafts) to enter the matching narrow shell (`.#js`, `.#rs`, etc.) and verify `nix.moq.dev` caches the layered shells cleanly.
   - Measure closure size (store path count and download MiB) and `nix develop` eval + shellHook startup time before and after.
2. **Audit `rs/workspace-hack`**:
   - Measure build CPU and `mbx` cache hit rate before and after excluding heavy leaf-only third-party crates/features in `.config/hakari.toml` (`final-excludes` / `unify-target-host` / build-deps).
   - Keep only exclusions that show a net build-time win across both isolated leaf edits and full-workspace builds without hurting `mbx` cross-target reuse.

Public API: none. Wire: none.

## Related

- [Audit build and CI cost](/quest/m3/audit-cost.md) - Nightly runner-minutes and Nix setup baselines
