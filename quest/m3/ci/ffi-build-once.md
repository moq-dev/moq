# [M] Nightly compiles each moq-ffi library once

## Goal

A Nightly run compiles moq-ffi once per target. The Python wheels package the libraries `release-shared-ffi.yml`'s `Shared moq-ffi` build made, and the two Dart package checks generate their bindings from that build's x86_64 Linux library, instead of each compiling the crate again. Release tags still publish every package they publish today, with the same targets, features, and Python glibc floor.

## Plan

Asked 2026-11-30 (maintainer, cross-repo CI planning): stop Nightly building moq-ffi for the same targets twice in "Shared moq-ffi" and "Release Dart FFI", plus the Python wheels. Since 2026-12-01 (maintainer), the release dry runs are part of [moq's release checks](/quest/m0/release-checks.md), which every release candidate runs, so each duplicate build also lengthens every release.

What Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) actually built (agent finding, 2026-11-30):

- `Release FFI / Shared moq-ffi` compiles nine targets with `cargo build-ffi`, which `.cargo/config.toml` defines as `--features openh264`, "as releases ship it". The targets are four desktop (x86_64 and aarch64 Linux on `ubuntu-latest` and `ubuntu-24.04-arm`, aarch64 macOS, x86_64 Windows), three Android, and two iOS. macOS took 57 runner-minutes and Windows 22.
- `Release FFI / Release Dart FFI` does not rebuild those targets. Since [moq-dev/moq#9339](https://github.com/moq-dev/moq/pull/9339), the coordinator calls it with `reuse-native: true`, and its `Plan targets` job builds only the two Apple targets Shared lacks: `x86_64-apple-darwin` (14 macOS minutes) and `x86_64-apple-ios` (21). [Drop x86_64 macOS](/quest/m0/drop-x86-macos.md) deletes `x86_64-apple-darwin` (decided 2026-12-01) and probably `x86_64-apple-ios`, which [ffi-exporter](/quest/m3/ffi-exporter.md) drops anyway (decided 2026-11-25). Building every Dart target twice happens only in `release-gate.yml`'s release-PR dry run, which calls `release-dart-ffi.yml` without `reuse-native`.
- Both Dart package checks, `Release Dart / Check package` and `Release FFI / Release Dart FFI / Check pub package`, run `just dart generate`. `sh/dart/generate.sh` compiles a debug x86_64 Linux `testing,openh264` cdylib to generate the bindings from, about 4 minutes each.
- `Release Py FFI` (`release-py-ffi.yml`) runs maturin on Shared's four desktop targets with the same `openh264` feature (`pyproject.toml`), then builds a fifth x86_64 Linux wheel from the sdist: 55 runner-minutes, 16 of them on macOS. On macOS and Windows, the wheel's library is the same build as Shared's. On Linux it is not: the wheels build in manylinux_2_28 (glibc 2.28, the floor they advertise), while Shared's Linux libraries link the runner's glibc 2.39.

So reuse needs two things: a wheel assembled from a prebuilt library and its generated Python bindings instead of maturin's own build, and Shared's Linux legs built at the manylinux_2_28 floor. The second change also lowers the glibc floor of every binding that ships those libraries (Go, Kotlin, C++, C), so it reruns [cpp-ffi-reuse](/quest/m3/cpp-ffi-reuse.md)'s four-host installed-consumer gates, as that quest requires after a build change.

Overlap checked:

- [ffi-exporter](/quest/m3/ffi-exporter.md) replaces `release-py-ffi.yml`, `release-dart-ffi.yml`, `dart/moq_ffi`'s generation, and the maturin section of `pyproject.toml` with the single `release.yml` that rust2's `package.py init` writes. It ships no sdist. That reaches this Goal for Python and Dart, but only in the second breaking binding release after the `0.22.0` cut.
- [cpp-ffi-reuse](/quest/m3/cpp-ffi-reuse.md) already has Nightly's C++ and C packages reuse Shared's archives (`reuse-native: true` in `nightly.yml`).
- `libmoq` builds `rs/libmoq`, a separate crate, so it is not a duplicate.

Public API: none. Shipped libraries change only under the interim option below, where the Linux glibc floor of every binding drops to 2.28.

## Waiting

- Maintainer: Nightly compiles moq-ffi again in the Python wheels (Shared's four desktop targets with the same features, plus an sdist wheel: about 55 runner-minutes, 16 on macOS) and in the two Dart package checks' binding generation (about 8 minutes). Reusing Shared's libraries needs a wheel assembler and Shared's Linux legs built at the wheels' manylinux_2_28 glibc floor. ffi-exporter replaces the Python and Dart workflows with one build per target, but only after the `0.22.0` cut. Remove the duplicates now, or leave them to ffi-exporter?
  - Leave it to ffi-exporter (Recommended) - delete this quest and add "Nightly compiles each target once for every binding" to ffi-exporter's Goal. The wheel assembler and the Dart generation change would be deleted when the exporter lands, and lowering the Linux floor reruns cpp-ffi-reuse's four-host gates first.
  - Interim now - Shared builds its Linux legs in manylinux_2_28, the Python job assembles wheels from Shared's libraries and generated bindings instead of running maturin, the sdist check moves to release tags, and `just dart generate` takes Shared's x86_64 Linux library. Saves about an hour of runner time a run until the exporter lands.

## Related

- [ffi-exporter](/quest/m3/ffi-exporter.md) - replaces the Python and Dart release workflows with one build per target
- [cpp-ffi-reuse](/quest/m3/cpp-ffi-reuse.md) - the C++ packages' reuse of the same shared build
- [Dart on iOS](/quest/m4/dart-ios.md) - may drop the iOS targets Dart ships
