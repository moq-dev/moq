# [L] Switch moq-ffi, all seven language wrappers, and CI/release workflows to rust2-ffi

## Goal

Add the pinned `kixel-ai/rust2` flake input, switch `rs/moq-ffi`, all seven language wrappers (`kt/`, `swift/`, `py/`, `go/`, `dart/`, `cpp/moq/`, `c/`), and every CI and release workflow that invokes UniFFI atomically onto `rust2-ffi` and `package.py init`'s `release.yml`, deleting `rs/uniffi-bindgen`, `nix/uniffi-dart-*`, `dart/uniffi.toml`, `.github/actions/uniffi-bindgen`, and the UniFFI dependencies without leaving Nightly red between PRs. Compile each native target once across Python, Swift, Dart, and Kotlin (with B2 signing/staging to `maven.moq.dev` waiting on `github-release` for `android-symbols.zip` and preserving `dev.moq:moq` wrapper publication), attach a baseline `api.json` to the last UniFFI `moq-ffi-v*` release, migrate `sh/api-diff/ffi.sh`, verify with `just gh test` and `just test interop --all`, and document every breaking rename and floor change for `MIGRATE.md`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ keep the in-repo binding switch and all UniFFI-consuming CI/release workflows in this single atomic cutover PR (gated on [rust2-prereqs](/quest/m3/ffi-exporter/rust2-prereqs.md) and `version.json` `phase = "api"`), because `nightly.yml` runs `release-py-ffi.yml`, `release-dart.yml`, `release-shared-ffi.yml`, `release-cpp.yml`, and `release-c.yml` against `main`, so deleting UniFFI before migrating those workflows turns Nightly red immediately.

Steps:
- **Flake & generator switch:** Add `rust2` (`github:kixel-ai/rust2/<rev>#ffi` pinned by `rust2-prereqs.md`) as a flake input; point `flake.nix`, `rs/moq-ffi/build.sh`, and `sh/` at it. Delete `rs/uniffi-bindgen`, the "five places" comments in `flake.nix`, `nix/uniffi-dart-*`, `dart/uniffi.toml`, `.github/actions/uniffi-bindgen`, and UniFFI dependencies.
- **Core & wrapper migration:**
  - Switch `rs/moq-ffi` using the curated facade settled in `rust2-prereqs.md`, shrinking `moq-ffi` to genuinely new API and reporting per-target native library sizes before and after.
  - Rename `MoqAudioEncoderFinished` back to `MoqAudioEncoderFinish` (updating every wrapper's `EncoderFinish` alias).
  - Update `c/moq` (`probe.c`, `shutdown.c`, docs) for GLib-style CamelCase C types (`MoqError`, `<Enum>Tag`, `<Function>Callback`) and `bool cancelled` right after `user_data` in async callbacks.
  - Regenerate and update `kt/`, `swift/` (accepting `MoqFfi` module name), `py/`, `go/` (deleting the negative-duration guard and adding a negative-duration test), `dart/`, `cpp/moq/`, and `c/`. Keep `rs/moq-ffi/AGENTS.md` open-set shapes (selector objects, `Unknown` variants, null `max_age`), `Moq` facade, and `MoqError` variants intact.
  - Migrate `sh/api-diff/ffi.sh` off downloading the Dart Linux `.so` + `uniffi-bindgen-cpp` onto diffing the exporter's API records (diffing once against the last UniFFI binding surfaces).
- **Atomic CI & release workflow cutover (keep Nightly green and one publisher per artifact):**
  - Run `package.py init --manifest-path rs/moq-ffi/Cargo.toml --swift-mirror moq-dev/moq-swift-ffi --maven-group dev.moq` at the pinned `rust2` rev with `features: openh264` and the B2/custom Maven mode from `rust2-prereqs.md` (keeping Maven Central off without hand edits a re-init would overwrite, signing `<crate>-maven` once into a staging artifact, and waiting on `github-release` before uploading to `maven.moq.dev`).
  - Retire `release-py-ffi.yml`, `release-swift-ffi.yml`, `release-dart-ffi.yml`, `release-kt-ffi.yml`, `release-shared-ffi.yml`, `release-ffi.yml`, `sh/swift/{package,verify,publish}-ffi.sh`, `dart/moq_ffi` (hook, `pubspec.yaml`, packaging, and tests replaced by the export's `dart/`), the maturin section of `pyproject.toml`, and Dart's duplicate leg from `sh/dart/package.sh`.
  - **Go, Kotlin, and Swift FFI publishers + wrapper completion triggers:**
    - Keep `moq.dev/moq-ffi` Go module publication working (either published directly by `rust2`'s `release.yml` or via a migrated `release-go-ffi.yml` consuming `rust2-ffi` Go bindings and native artifacts), and update `.github/workflows/release-go.yml`'s `workflow_run` trigger plus `sh/gh/ffi.py` (and `sh/gh/ffi.test.ts`) to match the new FFI workflow and Go/Kotlin/Swift publisher job names so deferred `release`-branch wrapper runs (`moq.dev/moq@latest`, `release-swift-lib.yml`, `release-kt-lib.yml`) still fire after every `moq-ffi-v*` release.
    - Retiring `release-kt-ffi.yml` / `release-shared-ffi.yml`'s Kotlin job guarantees only the new `release.yml` publishes `dev.moq:moq-ffi` on `moq-ffi-v*` tags; wire `dev.moq:moq` wrapper publication to follow the new FFI publisher (so FFI tags keep publishing matching `dev.moq:moq`), and update `release-kt-lib.yml` off UniFFI bindings onto `rust2-ffi`.
  - Migrate every remaining workflow that ran UniFFI or `uniffi-bindgen` (`nightly.yml`, `release-dart.yml`, `release-py.yml`, `release-swift-lib.yml`, `release-go.yml`, `release-cpp.yml`, `release-c.yml`, `c.yml`, `cpp.yml`, `platform.yml`) onto `rust2-ffi` outputs so zero UniFFI references remain in `.github/`.
  - Generate and attach baseline `api.json` to the latest UniFFI-era `moq-ffi-v*` GitHub release so `rust2`'s API history check passes on the first exporter release.
- **Migration notes & verification:** List every generated/wrapper rename and packaging/floor change (Python 3.11, macOS 13, Swift 6.2, iOS 16.0, Android API 26, no Python sdist, `MoqFfiFFI.xcframework.zip`, Dart loses `user_defines` and `.sha256` assets) in PR `## Impact` / `MIGRATE.md`. Run `just check`, `just gh test`, and `just test interop --all`.

Public API: breaking in every binding and FFI release package (`phase = "api"`; mark `!`). Generated C types become CamelCase with `bool cancelled` async callbacks, `MoqAudioEncoderFinished` -> `MoqAudioEncoderFinish`, Swift FFI module `MoqFFI` -> `MoqFfi`, generated re-exported names may change, and FFI package floors tighten as listed above. Wire: none.

## Waiting

- Maintainer: open `version.json` `phase = "api"` (verify `version.json` reports `"phase": "api"`).

## Required

- [Land upstream rust2 prerequisites](/quest/m3/ffi-exporter/rust2-prereqs.md) - pins the `rust2` rev, curated facade mechanism, Android/iOS floors, and generator fixes
