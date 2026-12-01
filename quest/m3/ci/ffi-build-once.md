# [M] Nightly compiles each moq-ffi library once

## Goal

A Nightly run compiles moq-ffi once per target: every binding package it dry-runs (Go, Kotlin, Swift, Dart, C++, C, and the Python wheels) packages a library from `release-shared-ffi.yml`'s `Shared moq-ffi` build, rather than compiling the crate again for a target that build already covers. Release tags keep building the same way, and no package loses a target or a feature it ships today.

## Plan

Asked 2026-11-30 (maintainer, cross-repo CI planning): stop Nightly building moq-ffi for the same targets twice in "Shared moq-ffi" and "Release Dart FFI", plus the Python wheels. Heavy suites will run up to four times a day, so each duplicate build counts four times.

What Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) actually built (agent finding, 2026-11-30):

- `Release FFI / Shared moq-ffi` compiles nine targets with default features: four desktop (x86_64 and aarch64 Linux on `ubuntu-latest` and `ubuntu-24.04-arm`, aarch64 macOS, x86_64 Windows), three Android, and two iOS. macOS took 57 runner-minutes and Windows 22.
- `Release FFI / Release Dart FFI` does not rebuild those. Since [moq-dev/moq#9339](https://github.com/moq-dev/moq/pull/9339), the coordinator calls it with `reuse-native: true`, and its `Plan targets` job builds only the two Apple targets Shared lacks: `x86_64-apple-darwin` (14 macOS minutes) and `x86_64-apple-ios` (21). [ffi-exporter](/quest/m3/ffi-exporter.md) drops `x86_64-apple-ios` (decided 2026-11-25). Building every Dart target twice happens only in `release-gate.yml`'s release-PR dry run, which calls `release-dart-ffi.yml` without `reuse-native`.
- `Release Py FFI` (`release-py-ffi.yml`) runs maturin on the same four desktop targets, then builds a fifth x86_64 Linux wheel from the sdist: 55 runner-minutes, 16 of them on macOS. These libraries are not the same as Shared's. `pyproject.toml` enables `openh264`, the vendored OpenH264 that Rust keeps opt-in, and the Linux wheels build in manylinux_2_28 (glibc 2.28), where Shared's Linux libraries link the runner's glibc 2.39.

So the duplicate is the Python wheels, and removing it changes what ships. Either every binding gains `openh264` and Shared's Linux legs build at the manylinux_2_28 floor, or the wheels drop `openh264`.

Overlap checked:

- [ffi-exporter](/quest/m3/ffi-exporter.md) replaces `release-py-ffi.yml`, `release-dart-ffi.yml`, and the maturin section of `pyproject.toml` with the single `release.yml` that rust2's `package.py init` writes, built with `features: openh264`, and ships no sdist. That is this Goal for Python and Dart, but only in the second breaking binding release after the `0.22.0` cut.
- [cpp-ffi-reuse](/quest/m3/cpp-ffi-reuse.md) already has Nightly's C++ and C packages reuse Shared's archives (`reuse-native: true` in `nightly.yml`). Any change to how Shared builds Linux reruns its four-host installed-consumer gates, as that quest requires.
- `libmoq` builds `rs/libmoq`, a separate crate, so it is not a duplicate.

Public API: none. Shipped libraries change only under the interim option below (every binding gains OpenH264, and the Linux glibc floor drops to 2.28).

## Waiting

- Maintainer: Nightly's only duplicate moq-ffi build is the Python wheels (four desktop targets plus an sdist wheel, about 55 runner-minutes and 16 macOS minutes a run). They build a different variant from Shared moq-ffi (`openh264`, manylinux_2_28), and ffi-exporter already replaces the wheel and Dart workflows with one build per target. Remove the duplicate now, or leave it to ffi-exporter?
  - Leave it to ffi-exporter (Recommended) - delete this quest and add "Nightly compiles each target once for every binding" to ffi-exporter's Goal. An interim wheel repackager would be thrown away when the exporter lands, and it would ship OpenH264 in every binding and rerun cpp-ffi-reuse's four-host gates first.
  - Interim now - Shared moq-ffi enables `openh264` and builds its Linux legs in manylinux_2_28. The Python job packages Shared's libraries with its own uniffi bindings instead of running maturin, and the sdist check moves to release tags. Saves the 55 minutes a run until the exporter lands.

## Related

- [ffi-exporter](/quest/m3/ffi-exporter.md) - replaces the Python and Dart release workflows with one build per target
- [cpp-ffi-reuse](/quest/m3/cpp-ffi-reuse.md) - the C++ packages' reuse of the same shared build
- [Dart on iOS](/quest/m4/dart-ios.md) - may drop the iOS targets Dart ships
