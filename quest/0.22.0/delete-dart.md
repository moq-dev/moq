# [M] Delete experimental Dart and Flutter bindings

## Goal

Remove the experimental Dart and Flutter bindings (`dart/moq`, `dart/moq_ffi`), their generator fork and Nix patches, release/CI workflows, scripts, and docs from `moq` so every FFI change stops paying Dart's maintenance and CI tax.

Non-goals: removing `py/`, `go/`, `kt/`, `swift/`, `cpp/moq`, `c/moq`, or `rs/moq-ffi`; unpublishing already-released `pub.dev` versions (add a deprecation note only if pub.dev allows it without extra credentials).

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` feature audit): ✅ delete `dart/` now while keeping `py`, `go`, `kt`, `swift`, and `cpp/moq` (rejected: deleting `go/`; deleting `kt/` and `swift/`; keeping `dart/` until `rust2`'s exporter lands). Why: Dart is explicitly experimental and exempt from `version.json`, has zero internal consumers, has zero interop or smoke coverage, is untested on iOS, and requires 3 local Nix patches on a custom `uniffi-dart` fork plus 9-target shared-lib release workflows (~300 commits in 90 days).

Steps:
- Delete `dart/` (`dart/moq`, `dart/moq_ffi`, `dart/README.md`, `dart/justfile`), `sh/dart/`, `.github/workflows/release-dart.yml`, `.github/workflows/release-dart-ffi.yml`, `doc/lib/dart/`, and `nix/uniffi-dart-*` (patches and lockfile).
- Remove `uniffi-dart` inputs, overlays, packages, and dev-shell references from `flake.nix` and `flake.lock`.
- **Preserve shared FFI API diff baseline (`sh/api-diff/ffi.sh:60`)**: `sh/api-diff/ffi.sh` currently downloads `*-x86_64-unknown-linux-gnu-libmoq_ffi.so` from the latest `moq-ffi-v*` release, an asset attached by `release-dart-ffi.yml`. Update `sh/api-diff/ffi.sh` to extract the baseline Linux `libmoq_ffi.so` from the retained C++ release archive (or shared-FFI archive) so Nightly and the release queue keep passing after the next `moq-ffi-v*` release ships without Dart assets.
- Remove Dart targets, dispatch rules, API-diff checks, release/smoke hooks, size checks, and references across `justfile`, `version.json` (drop the `"dart": ["moq"]` exemption), `sh/dispatch.sh`, `sh/release/`, `sh/api-diff/`, `sh/size/`, `.github/ffi.md`, `.github/workflows/`, `README.md`, `AGENTS.md`, `doc/lib/index.md`, `doc/lib/layers.md`, `doc/setup/repository.md`, and `rs/moq-ffi/`.
- Run `just check` and `quest check` to confirm no broken links, dispatch rules, or workflow references remain.

Public API: removes experimental `dart/moq` (exempt in `version.json`) and its generated experimental companion `dart/moq_ffi` (which follows `moq-ffi-v*` tags on pub.dev; `dart/README.md` marks Dart experimental and subject to breaking changes in any release, and the maintainer explicitly chose immediate removal in `0.22.0` for velocity/CI savings; document the retirement of both packages in PR Impact and `MIGRATE.md`). Wire: none.
