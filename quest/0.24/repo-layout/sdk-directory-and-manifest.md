# [M] Collapse language bindings under sdk/ with a shared sdk/manifest.toml

## Goal

Collapse the six remaining top-level language binding directories (`c/`, `cpp/moq/`, `go/`, `kt/`, `py/`, `swift/`) under `sdk/{c,cpp,go,kt,py,swift}/` with a uniform per-SDK layout, and introduce `sdk/manifest.toml` as the single source of truth for SDK targets, version locations, FFI requirements, doc samples, and benchmarks.

Non-goals: moving root `pyproject.toml` / `uv.lock` out of root while `maturin` still builds `moq-ffi` from the workspace root (tracked in [py-manifest-into-sdk](/quest/parked/py-manifest-into-sdk.md)); replacing UniFFI with `kixel-ai/rattle2` `snek ffi` v2 (`quest/m18/README.md`); retiring `rs/libmoq` (tracked in [c-retire](/quest/parked/c-retire.md)).

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ collapse all non-JS bindings under `sdk/` with `sdk/manifest.toml`, sequenced after `delete-dart` so Dart is not moved before deletion, and defer moving root `pyproject.toml` + `uv.lock` until a replacement FFI generator drops `maturin` (rejected: keeping 6 top-level language dirs with a manifest only; leaving bindings scattered).

Steps:

1. **Move binding directories**:
   - `c/moq/` -> `sdk/c/`
   - `cpp/moq/` -> `sdk/cpp/` (sharing root `.clang-format` with `sdk/c/`)
   - `go/` -> `sdk/go/` (preserving Go import paths and whichever Go publisher is active when this lands, whether `go.moq.dev` or mirror staging)
   - `kt/` -> `sdk/kt/`
   - `py/` -> `sdk/py/` (updating every `py/` path in root `pyproject.toml`: `readme`, `python-source`, `[tool.uv.workspace]` `members`, and `[tool.pyright]` `include` and `extraPaths`, until [py-manifest-into-sdk](/quest/parked/py-manifest-into-sdk.md) moves the root manifest too)
   - `swift/` -> `sdk/swift/` (preserving Swift mirror staging into `moq-dev/moq-swift` and `moq-dev/moq-swift-ffi`)
2. **Expand `sdk/manifest.toml` and `rs/xtask sdk`**:
   - Declare each SDK's directory, version file/pattern, FFI dependency constraint pattern, doc-sample runner, in-process FFI bench command, and release target matrix in `sdk/manifest.toml`.
   - Drive `just sdk check|fix|bench|package [--lang ...]` through `rs/xtask` reading `sdk/manifest.toml`, deleting per-language boilerplate scripts under `sh/{c,cpp,go,kt,py,swift}/` that duplicate the same flow.
   - Parameterize duplicated `release-*-ffi.yml` / `release-<lang>*.yml` wrapper steps via reusable workflow templates (UniFFI stays supported until `kixel-ai/rattle2` `snek ffi` v2 replaces it).
3. **Update references**:
   - Update `justfile`, `sdk/justfile`, `quest.toml` / `sh/dispatch.sh`, `.github/workflows/`, `.github/ffi.md`, `test/interop/`, `RELEASE.md`, `AGENTS.md`, `doc/setup/repository.md`, and `doc/lib/`.
   - Note: keep Go/Swift mirror publishing paths and published package names unchanged so downstream consumers see zero breaking change.
4. Verify with `just ci` and `just test interop --all`.

Public API: none (all published package names, import paths, and mirror repo layouts stay identical). Wire: none.

## Related

- [Move root pyproject.toml and uv.lock into sdk/py/](/quest/parked/py-manifest-into-sdk.md) - completes Python's move once `snek ffi` v2 drops maturin
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - removes the legacy hand-written C crate beside `sdk/c/`
