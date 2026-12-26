# [M] Single-source moq-ffi Nix/CMake pinning, js/workspaces.json, and -wip ALPN policy

## Goal

Eliminate recurring multi-repo version-pin drift and silent wire skew by: (1) exporting a canonical `moq-ffi` prebuilt native package from `flake.nix` (beside `uniffi-bindgen-cpp`) and tightening `cpp/moq/cmake/moq-ffi.cmake` against stale `MOQ_FFI_DIR` / `CMAKE_BUILD_TYPE` mismatches, (2) maintaining a checked `js/workspaces.json` manifest of publishable/consumable JS packages for submodule consumers, and (3) documenting the staging `-wip` ALPN bump rule in `RELEASE.md` and `AGENTS.md`.

Non-goals: moving SDK directories into `sdk/` (tracked in [Move SDK bindings into sdk/ with manifest](/quest/0.24/repo-layout/sdk-directory-and-manifest.md)), cutting the `cpp-v*` release itself (tracked in [Cut cpp-v* release](/quest/0.22.0/release/cpp-release.md)), or changing any frozen wire protocol.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Plan all three pinning and wire-discipline guardrails together in `0.22.x`: (1) expose `moq-ffi` cleanly in `flake.nix` (beside existing `uniffi-bindgen-cpp`) and harden `cpp/moq/cmake/moq-ffi.cmake`; (2) maintain and check `js/workspaces.json`; (3) document in `RELEASE.md` / `AGENTS.md` that once staging relays deploy a `-wip` ALPN, wire-breaking edits bump its suffix (e.g. `-wip.2`) rather than mutating the same ALPN string in place (rejected: dropping `-wip` ALPN policy; dropping both `js/workspaces.json` and `-wip` policy).

Verified state on `main` (`7ae570519b`):
- `flake.nix:670-680` and `nix/overlay.nix:69-175`: `flake.nix` exports `uniffi-bindgen-cpp`, `libmoq`, `moq`, `moq-relay`, and `moq-gst`, but does **not** export a `moq-ffi` package matching `cpp/moq/cmake/moq-ffi.cmake`'s expected `MOQ_FFI_DIR` layout (`manifest.json`, `lib/libmoq_ffi.{a,so|dylib}`, `native-libs.txt`), forcing downstream `moq-dev/obs` (`flake.nix`) to pin `moq-ffi` via a separate GitHub release tarball URL + hash beside its `moq` flake input.
- `cpp/moq/cmake/moq-ffi.cmake:114-175`:
  - Checks that `_input_version` in `MOQ_FFI_DIR/manifest.json` is valid semver, but does not provide an explicit source-override switch (`MOQ_FFI_FROM_SOURCE`) or detect when an inherited `MOQ_FFI_DIR` points at a different version than `cpp/moq/FFI_VERSION`. Note that `cpp/moq/FFI_VERSION` (`0.22.5` at this head) moves independently of `rs/moq-ffi/Cargo.toml` (`0.22.4` at this head), and both `cpp/moq/build.sh:58-68` and `c/moq/build.sh:59-68` fetch the prebuilt archive matching `cpp/moq/FFI_VERSION` and pass `-DMOQ_FFI_DIR="$FFI_DIR"` to in-tree `cpp/moq` / `c/moq`.
  - Lines 160-163 check `CMAKE_BUILD_TYPE STREQUAL "Debug"` at configure time even under multi-config generators or `--config Release`, producing an unoptimized Debug `moq-ffi` staticlib when a caller configures with `-DCMAKE_BUILD_TYPE=Debug` and builds `--config Release`.
- `package.json:27-62`: lists 33 workspaces mixing library packages (`js/*`), docs, demos, benchmarks, and tests; submodule consumers (`moq-dev/moq.pro`, `kixel-ai/kixel.ai`, `moq-dev/hang.live`, `moq-dev/studio`) each hardcode subsets of `moq/js/*` in their own root `package.json` and break whenever packages are added, renamed, or deleted.
- `AGENTS.md:32` says unpublished `-wip` versions change freely, without stating that once staging deploys a `-wip` ALPN, mutating the wire under the same ALPN string causes silent skew between staged relays and clients instead of clean negotiation failure.

Implementation guidance:
- **1. Nix `moq-ffi` package & `cpp/moq/cmake/moq-ffi.cmake`**:
  - In `nix/overlay.nix` and `flake.nix`: add `moq-ffi` built from `rs/moq-ffi` (matching `.cargo/config.toml`'s `build-ffi` feature set, outputting `manifest.json`, `lib/{static,dynamic}`, `native-libs.txt`, and third-party notices just like `rs/moq-ffi/build.sh` and `libmoq` in `nix/overlay.nix`) and re-export `moq-ffi` alongside `uniffi-bindgen-cpp` in `flake.nix` `packages`.
  - In `cpp/moq/cmake/moq-ffi.cmake`:
    - Add an explicit `MOQ_FFI_FROM_SOURCE` (default `OFF`) option that ignores any inherited `MOQ_FFI_DIR` and builds from the checkout cleanly. When `MOQ_FFI_DIR` is used without `MOQ_FFI_FROM_SOURCE`, compare `manifest.json`'s `version` against `cpp/moq/FFI_VERSION` when `FFI_VERSION` is non-empty (emitting a clear warning on mismatch rather than hard-failing against `rs/moq-ffi/Cargo.toml`, since `FFI_VERSION` moves independently of `Cargo.toml`), and keep `cpp/moq/build.sh` and `c/moq/build.sh` working both with and without `--ffi-dir`.
    - Fix the `CMAKE_BUILD_TYPE` guard: respect multi-config generators (`$<CONFIG:Debug>` or `CMAKE_CONFIGURATION_TYPES`) and allow an explicit `MOQ_FFI_PROFILE` (`Release`/`Debug`, defaulting to `Release` for multi-config or non-`Debug` single-config) so `--config Release` never silently links a Debug `moq-ffi` staticlib.
    - Keep `cpp/moq` and `c/moq` CMake checks green.
- **2. Canonical `js/workspaces.json` manifest**:
  - Add `js/workspaces.json` listing the canonical `js/*` library workspaces (with clear structure so submodule consumers can either verify against it or import/sync from it, distinguishing publishable/shared libraries under `js/` from `doc/`, `demo/`, `bench/`, and `test/`).
  - Add a check in `just js check` (and auto-sync in `just js fix` if generated from root `package.json` `js/*` entries) that fails whenever `js/workspaces.json` drifts from the actual `js/*/package.json` workspace set.
- **3. Staging `-wip` ALPN suffix rule (`RELEASE.md` & `AGENTS.md`)**:
  - Follow `quest guide prompting` (keep `AGENTS.md` tiny: one concise clause on existing line 32, and put the rationale/workflow in `RELEASE.md`): state that unpublished `-wip` versions change freely before staging deployment, and once staging deploys a `-wip` ALPN, wire-breaking edits bump its suffix (for example `moq-lite-08-wip` -> `moq-lite-08-wip.2`) rather than mutating the wire under the same ALPN string.
- **Tests & verification**:
  - Verify `nix build .#moq-ffi .#uniffi-bindgen-cpp` (on Linux/macOS), CMake tests for `MOQ_FFI_DIR` vs `cpp/moq/FFI_VERSION` warning / `MOQ_FFI_FROM_SOURCE` / Release-vs-Debug profile selection, `cpp/moq/build.sh` and `c/moq/build.sh` compatibility, and `just js check` catching a simulated drift in `js/workspaces.json`.
  - Run `just check`.
- **Downstream follow-ups**:
  - Once landed, `moq-dev/obs` (`flake.nix`, `plugin/CMakeLists.txt`) can consume `moq.packages.${system}.moq-ffi` directly from its single `moq` flake input, and submodule JS consumers (`moq-dev/moq.pro`, `kixel-ai/kixel.ai`, `moq-dev/hang.live`, `moq-dev/studio`) can validate their `workspaces` against `moq/js/workspaces.json`.

Public API: additive (Nix flake package `moq-ffi`, CMake options/guards in `cpp/moq/cmake/moq-ffi.cmake`, `js/workspaces.json`, and `RELEASE.md`/`AGENTS.md` policy). Wire: none.

## Related

- [Cut cpp-v* release](/quest/0.22.0/release/cpp-release.md) - published `moq-cpp` archive release for non-Nix consumers
- [Move SDK bindings into sdk/ with manifest](/quest/0.24/repo-layout/sdk-directory-and-manifest.md) - `0.24` SDK layout and manifest consolidation
- [Add version capability filtering to moq-net and @moq/net](/quest/0.22.x/version-capability-filter.md) - insulates callers from `-wip` and draft version string changes
