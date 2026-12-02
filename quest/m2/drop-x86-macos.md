# [S] Drop x86_64 macOS from CI and release artifacts

## Goal

No CI job, release check, or release artifact targets x86_64 macOS (`x86_64-apple-darwin`, the Intel iOS simulator's `x86_64-apple-ios`, or a `macos-13` or `macos-15-intel` runner), and a build or smoke run on an Intel Mac fails with a message that says it is unsupported. The release notes of the next release that ships without them say so.

## Plan

Decided 2026-12-01 (maintainer, cross-repo release model): ✅ drop x86_64 macOS (`macos-15-intel`, `macos-13`, `x86_64-apple-darwin`) from CI, the release checks, and release artifacts.

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)): ✅ drop `x86_64-apple-ios` now with x86_64 macOS (rejected: keeping it until [ffi-exporter](/quest/m3/ffi-exporter.md), which drops it anyway, decided 2026-11-25). It serves only the Intel Macs this drop stops supporting and Rosetta simulator destinations on Apple silicon, which arm64 simulators replace, costs 21 macOS minutes a Nightly, and the release notes list both drops together.

User-visible drop, for the release notes: the Dart `moq_ffi` package no longer ships native libraries for Intel Macs (`x86_64-apple-darwin`) or the iOS simulator on them (`x86_64-apple-ios`), so a Flutter or Dart app built on or for an Intel Mac, or run in an x86_64 iOS simulator under Rosetta on Apple silicon, fails to load it. No other package shipped x86_64 macOS: the Python wheels, Swift XCFramework, C and C++ archives, Homebrew bottles, and moq-relay, moq-cli, and moq-gst tarballs are aarch64-only on macOS already, and no workflow runs on a `macos-13` or `macos-15-intel` runner. The breaking release that carries it lists it in `dart/moq_ffi`'s `MIGRATE.md` and CHANGELOG.

Where x86_64 macOS remains, checked on `main` at `182efdf2f1`:

- `.github/workflows/release-dart-ffi.yml`'s `ALL` target list builds `x86_64-apple-darwin` (14 macOS minutes a Nightly) and `x86_64-apple-ios` (21).
- `dart/moq_ffi/hook/build.dart` maps `Architecture.x64` on macOS to `x86_64-apple-darwin`, and the x64 iOS simulator to `x86_64-apple-ios`. Make both fail with an unsupported-platform error instead of a missing download.
- `sh/size/release.test.py` expects `dart-lib-x86_64-apple-ios`; `.github/ffi.md` names both targets as the two Dart builds beside the shared ones; `rs/moq-ffi/README.md` shows building `x86_64-apple-ios`; `sh/swift/simulator.sh` checks `x86_64-apple-ios` builds with `openh264`.
- `test/smoke/smoke.sh` maps `Darwin/x86_64` to `x86_64-apple-darwin` twice. Fail loud there instead.

Delete rather than leave a dead branch.

Public API: none. Shipped platforms: Dart `moq_ffi` loses Intel macOS and the Intel iOS simulator.

## Related

- [moq's release checks take about 20 minutes](/quest/m3/ci/release-checks-fast.md) - the macOS minutes this saves
- [ffi-exporter](/quest/m3/ffi-exporter.md) - its Dart package drops `x86_64-apple-ios` too
- [kixel-ai/quest's Intel macOS drop](https://github.com/kixel-ai/quest/blob/7f7bdef44108ff79d1d4b9e10804eb83a43ed44c/quest/m0/ci/drop-intel-macos.md) - the same decision in Quest's own CI
