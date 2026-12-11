# [M] Collapse language bindings under sdk/ with a shared sdk/manifest.toml

## Goal

Collapse the six remaining top-level language binding directories (`c/`, `cpp/moq/`, `go/`, `kt/`, `py/`, `swift/`) under `sdk/{c,cpp,go,kt,py,swift}/` with a uniform per-SDK layout, move `cpp/obs/` out of `cpp/` to top-level `obs/` (until [extract-obs-to-ingest](/quest/0.24/extract-obs-to-ingest.md) extracts it), move `.clang-format` out of `cpp/obs/` into a neutral location, and introduce `sdk/manifest.toml` as the single source of truth for SDK targets, version locations, FFI requirements, doc samples, and benchmarks.

Non-goals: moving root `pyproject.toml` / `uv.lock` out of root while `maturin` still builds `moq-ffi` from the workspace root (tracked in [py-manifest-into-sdk](/quest/0.24/py-manifest-into-sdk.md)); replacing UniFFI with `rust2-ffi` (tracked in [ffi-exporter](/quest/m3/ffi-exporter.md)); retiring `rs/libmoq` (tracked in [c-retire](/quest/m3/release/c-retire.md)).

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ collapse all non-JS bindings under `sdk/` with `sdk/manifest.toml`, sequenced after `delete-dart` so Dart is not moved before deletion, and defer moving root `pyproject.toml` + `uv.lock` until `ffi-exporter` drops maturin (rejected: keeping 6 top-level language dirs with a manifest only; leaving bindings scattered).

Steps:

1. **Move binding directories**:
   - `c/moq/` -> `sdk/c/`
   - `cpp/moq/` -> `sdk/cpp/` (and move `cpp/obs/` -> `obs/` so `cpp/` is removed and `sdk/cpp/` has zero OBS coupling; move `cpp/obs/.clang-format` to root `.clang-format` so `sdk/c`, `sdk/cpp`, and `obs/` all share it cleanly)
   - `go/` -> `sdk/go/` (preserving Go import paths and whichever Go publisher is active when this lands, whether `go.moq.dev` or mirror staging)
   - `kt/` -> `sdk/kt/`
   - `py/` -> `sdk/py/` (updating every `py/` path in root `pyproject.toml`: `readme`, `python-source`, `[tool.uv.workspace]` `members`, and `[tool.pyright]` `include` and `extraPaths`, until [py-manifest-into-sdk](/quest/0.24/py-manifest-into-sdk.md) moves the root manifest too)
   - `swift/` -> `sdk/swift/` (preserving Swift mirror staging into `moq-dev/moq-swift` and `moq-dev/moq-swift-ffi`)
2. **Add `sdk/manifest.toml` and wire `rs/xtask sdk`**:
   - Declare each SDK's directory, version file/pattern, FFI dependency constraint pattern, doc-sample runner, in-process FFI bench command, and release target matrix in `sdk/manifest.toml`.
   - Drive `just sdk check|fix|bench|package [--lang ...]` through `rs/xtask` reading `sdk/manifest.toml`, deleting per-language boilerplate scripts under `sh/{c,cpp,go,kt,py,swift}/` that duplicate the same flow.
   - Parameterize duplicated `release-*-ffi.yml` / `release-<lang>*.yml` wrapper steps via reusable workflow templates only where not already scheduled for replacement by `rust2-ffi`'s `release.yml` (`ffi-exporter`).
3. **Update references**:
   - Update `justfile`, `sdk/justfile`, `quest.toml` / `sh/dispatch.sh`, `.github/workflows/`, `.github/ffi.md`, `test/interop/`, `RELEASE.md`, `AGENTS.md`, `doc/setup/repository.md`, and `doc/lib/`.
   - Note: keep Go/Swift mirror publishing paths and published package names unchanged so downstream consumers see zero breaking change.
4. Verify with `just ci` and `just test interop --all`.

Public API: none (all published package names, import paths, and mirror repo layouts stay identical). Wire: none.

## Required

- [Delete experimental Dart and Flutter bindings](/quest/0.22.0/delete-dart.md) - removes `dart/` first so it is not moved under `sdk/`
- [Add targeted Rust xtask for shared relay harness and slim justfiles](/quest/0.22.0/repo-layout/xtask-harness-and-justfiles.md) - provides `rs/xtask` that reads `sdk/manifest.toml`

## Related

- [Move root pyproject.toml and uv.lock into sdk/py/](/quest/0.24/py-manifest-into-sdk.md) - completes Python's move once `ffi-exporter` drops maturin
- [Extract cpp/obs/ into moq-dev/ingest](/quest/0.24/extract-obs-to-ingest.md) - removes temporary top-level `obs/` once `moq-dev/ingest` adopts it
- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter.md) - replaces UniFFI generators and Python/Swift/Kotlin FFI release workflows
- [Retire the hand-written libmoq crate](/quest/m3/release/c-retire.md) - removes the legacy hand-written C crate beside `sdk/c/`
