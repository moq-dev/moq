# [L] Switch moq-ffi and all seven language wrappers to rust2-ffi

## Goal

Add the pinned `kixel-ai/rust2` flake input, switch `rs/moq-ffi` and all seven language wrappers (`kt/`, `swift/`, `py/`, `go/`, `dart/`, `cpp/moq/`, `c/`) from UniFFI to `rust2-ffi`, delete `rs/uniffi-bindgen` and `nix/uniffi-dart-*`, migrate `sh/api-diff/ffi.sh`, verify with `just test interop --all`, and document every breaking rename for `MIGRATE.md`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split the core in-repo binding switch into its own PR gated on [rust2-prereqs](/quest/m3/ffi-exporter/rust2-prereqs.md) and `version.json` `phase = "api"`.

Steps:
- Add `rust2` (`github:kixel-ai/rust2/<rev>#ffi` pinned by `rust2-prereqs.md`) as a flake input; point `flake.nix`, `rs/moq-ffi/build.sh`, and `sh/` at it. Delete `rs/uniffi-bindgen`, the "five places" comments in `flake.nix`, `nix/uniffi-dart-*`, `dart/uniffi.toml`, and UniFFI dependencies.
- Switch `rs/moq-ffi` using the curated facade settled in `rust2-prereqs.md`, shrinking `moq-ffi` to genuinely new API and reporting per-target native library sizes before and after.
- Rename `MoqAudioEncoderFinished` back to `MoqAudioEncoderFinish` (updating every wrapper's `EncoderFinish` alias).
- Update `c/moq` (`probe.c`, `shutdown.c`, docs) for GLib-style CamelCase C types (`MoqError`, `<Enum>Tag`, `<Function>Callback`) and `bool cancelled` right after `user_data` in async callbacks.
- Regenerate and update `kt/`, `swift/` (accepting `MoqFfi` module name), `py/`, `go/` (deleting the negative-duration guard and adding a negative-duration test), `dart/`, `cpp/moq/`, and `c/`. Keep `rs/moq-ffi/AGENTS.md` open-set shapes (selector objects, `Unknown` variants, null `max_age`), `Moq` facade, and `MoqError` variants intact.
- Migrate `sh/api-diff/ffi.sh` off downloading the Dart Linux `.so` + `uniffi-bindgen-cpp` onto diffing the exporter's API records (diffing once against the last UniFFI binding surfaces).
- List every generated and wrapper rename in the PR's `## Impact` section for `MIGRATE.md`. Run `just check` and `just test interop --all`.

Public API: breaking in every binding (`phase = "api"`; mark `!`). Generated C types become CamelCase with `bool cancelled` async callbacks, `MoqAudioEncoderFinished` -> `MoqAudioEncoderFinish`, Swift FFI module `MoqFFI` -> `MoqFfi`, and generated re-exported names may change. Wire: none.

## Waiting

- Maintainer: open `version.json` `phase = "api"` (verify `version.json` reports `"phase": "api"`).

## Required

- [Land upstream rust2 prerequisites](/quest/m3/ffi-exporter/rust2-prereqs.md) - pins the `rust2` rev, curated facade mechanism, Android/iOS floors, and generator fixes
