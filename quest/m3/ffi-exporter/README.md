# Switch moq's bindings to rust2's exporter

## Goal

Move `moq`'s bindings (Kotlin, Swift, Python, Go, Dart, C++, and C) off the four pinned `kixelated/uniffi-*` forks (`uniffi-rs`, `uniffi-bindgen-go`, `uniffi-bindgen-cpp`, `uniffi-dart`) onto [rust2's exporter](https://github.com/kixel-ai/rust2/blob/main/ffi/README.md) (`rust2-ffi`), deleting `rs/uniffi-bindgen`, `nix/uniffi-dart-*`, `.github/actions/uniffi-bindgen`, and the UniFFI dependency atomically with every CI/release workflow cutover, compiling each native target once in Nightly/releases, and archiving the four `kixelated/uniffi-*` forks.

This epic has no work of its own beyond its children.

## Plan

Decided 2026-11-02 (maintainer, `/quest-unblock`): ✅ skip `rust2`'s UniFFI fork and switch straight to `rust2`'s exporter (`rust2-ffi`).

Decided 2026-11-16 (maintainer, `/quest-plan`): ✅ accept two breaking binding releases (`0.22.0` shipped on UniFFI; this switch is the `0.23.0` breaking binding release; generated names the wrappers re-export may change, each listed in `MIGRATE.md`).

Decided 2026-11-17, 2026-11-25, and 2026-11-29 (maintainer): ✅ accept `rust2`'s release template conventions (`Python 3.11`, `macOS 13`, `Swift 6.2`, `iOS 16.0`, no sdist, `MoqFfi` Swift module, no Dart `user_defines` override, `swift-mirror` and `pub` GitHub environments), keep Kotlin published to self-hosted `maven.moq.dev` on Backblaze B2 (waiting on `github-release` so `android-symbols.zip` is public before the stripped AAR publishes), and export a curated facade rather than every `pub` item of `moq-net`/`moq-mux`.

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)): ✅ Nightly's duplicate `moq-ffi` compiles (`Release Py FFI`, `Release Dart`) wait for this switch rather than adding an interim fix.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ convert the monolithic `quest/m3/ffi-exporter.md` into this 3-quest sequential epic (`rust2-prereqs` -> `switch-bindings` -> `external-cutover`), keeping binding-generator removal and all UniFFI-dependent CI/release workflow migrations atomic in `switch-bindings` so Nightly never goes red between PRs, dropping the stale `Required: release/cut.md` (`0.22.0` already shipped), stale fork-era prose, and already-landed items (`x86_64-apple-ios` drop, `MoqRoute::identity()` rename), and gating breaking binding/workflow changes on `version.json` `phase = "api"` (rejected: keeping as one `[L]` quest including external prereqs and publisher setup; Drop).
