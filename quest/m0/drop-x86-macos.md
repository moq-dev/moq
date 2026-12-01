# [S] Drop x86_64 macOS from CI and release artifacts

## Goal

No CI job, release check, or release artifact targets x86_64 macOS (`x86_64-apple-darwin`, or a `macos-13` or `macos-15-intel` runner), and a build or smoke run on an Intel Mac fails with a message that says it is unsupported. The release notes of the next release that ships without it say so.

## Plan

Decided 2026-12-01 (maintainer, cross-repo release model): ✅ drop x86_64 macOS (`macos-15-intel`, `macos-13`, `x86_64-apple-darwin`) from CI, the release checks, and release artifacts.

User-visible drop, for the release notes: the Dart `moq_ffi` package no longer ships a native library for Intel Macs (`x86_64-apple-darwin`), so a Flutter or Dart app built on or for an Intel Mac fails to load it. No other package shipped x86_64 macOS: the Python wheels, Swift XCFramework, C and C++ archives, Homebrew bottles, and moq-relay, moq-cli, and moq-gst tarballs are aarch64-only on macOS already, and no workflow runs on a `macos-13` or `macos-15-intel` runner. The breaking release that carries it lists it in `dart/moq_ffi`'s `MIGRATE.md` and CHANGELOG.

Where x86_64 macOS remains, measured on `main` at `403097cb32`:

- `.github/workflows/release-dart-ffi.yml`'s `ALL` target list builds `x86_64-apple-darwin` (14 macOS minutes a Nightly) and `x86_64-apple-ios` (21).
- `dart/moq_ffi/hook/build.dart` maps `Architecture.x64` on macOS to `x86_64-apple-darwin`, and the x64 iOS simulator to `x86_64-apple-ios`. Make an x64 macOS host fail with an unsupported-platform error instead of a missing download.
- `sh/size/release.test.py` expects `dart-lib-x86_64-apple-ios`; `.github/ffi.md` names both targets; `rs/moq-ffi/README.md` shows building `x86_64-apple-ios`; `sh/swift/simulator.sh` checks `x86_64-apple-ios` builds with `openh264`.
- `test/smoke/smoke.sh` maps `Darwin/x86_64` to `x86_64-apple-darwin` twice. Fail loud there instead.

Delete rather than leave a dead branch. `x86_64-apple-ios` depends on the Waiting item below.

Public API: none. Shipped platforms: Dart `moq_ffi` loses Intel macOS (and the Intel iOS simulator, if the Waiting item drops it).

## Waiting

- Maintainer: `x86_64-apple-ios` is the iOS simulator library for Intel Macs. Only Dart's `moq_ffi` ships it, and ffi-exporter already drops it when the exporter replaces the Dart package (decided 2026-11-25). Drop it now with x86_64 macOS?
  - Drop it now (Recommended) - it runs only on the Intel Macs this decision stops supporting, and it costs 21 macOS minutes a Nightly. The release notes list both drops together.
  - Keep it until ffi-exporter - Intel Mac developers keep running Dart apps in the iOS simulator until then, though their host library is gone.

## Related

- [moq's release checks take about 20 minutes](/quest/m0/release-checks-fast.md) - the macOS minutes this saves
- [ffi-exporter](/quest/m3/ffi-exporter.md) - its Dart package already drops `x86_64-apple-ios`
