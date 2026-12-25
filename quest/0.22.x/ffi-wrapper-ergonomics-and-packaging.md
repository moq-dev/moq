# [M] Polish FFI wrapper ergonomics, Swift macOS floor, and Python wheel coverage

## Goal

Eliminate high-friction non-Rust SDK adoption papercuts in `0.22.x` without breaking any public API: drop Swift's unused `ScreenCaptureKit` framework link (restoring macOS 12.0 compatibility), add Python resource-lifecycle context managers and buffer-protocol video frame inputs, and expand Linux Python wheel coverage to `musllinux` (Alpine/musl containers) with accurate wheel documentation.

Non-goals: native Android/Linux/Windows GPU zero-copy video surfaces (tracked in [ffi-surfaces-and-aec](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md)), UniFFI zero-copy read buffers (tracked in [ffi-zero-copy-reads](/quest/parked/ffi-zero-copy-reads.md)), `libmoq` retirement (tracked in [c-retire](/quest/parked/c-retire.md)), or `moq-auth` FFI bindings (deferred until `0.23` `moq-auth` settles).

## Plan

Decided 2026-12-25 (maintainer, cross-language FFI parity audit): ✅ ship strictly additive Swift/Python ergonomic and wheel-coverage fixes in `0.22.x` without touching `cpp/moq/FFI_VERSION` (which intentionally pins the last published `moq-ffi` release for C/C++ release archives and is already validated by `release-c.yml`/`release-cpp.yml`).

Steps:

1. **Swift unused framework cleanup & macOS 12.0 floor (`swift/Package.swift`, `swift/ffi/Package.swift.template`)**:
   - Audit actual undefined Apple symbols required by the `moq-ffi` staticlib (`rs/moq-ffi/Cargo.toml:35-38` disables `moq-video/capture`, so `ScreenCaptureKit` is never referenced; verify whether `AVFoundation` and `CoreGraphics` are referenced by `moq-video`/`moq-audio` decode/encode paths).
   - Remove `.linkedFramework("ScreenCaptureKit", ...)` (and any other verified-unused capture-only framework) from both `swift/Package.swift` and `swift/ffi/Package.swift.template`, lower `.macOS("12.3")` to `.macOS(.v12)`, and update the rationale comment in both manifests.
2. **Python context managers & buffer-protocol frame input (`py/moq-rs/moq/`)**:
   - Add `__enter__` / `__exit__` to `DecodedFrame` in `py/moq-rs/moq/video.py:34-70` (calling `close()` on exit so hardware decoder pools cannot silently stall on exception/GC delay) and update `doc/lib/py/` examples to use `with frame:`.
   - Add `close()` and `__enter__` / `__exit__` to `ContainerProducer` in `py/moq-rs/moq/media.py:276-298`.
   - Accept `bytes | bytearray | memoryview` (Python `Buffer` protocol, including NumPy contiguous views) on `video.Frame.data` / encoder write paths (converting via `bytes(...)` at the UniFFI boundary only when needed until [ffi-zero-copy-reads](/quest/parked/ffi-zero-copy-reads.md) lands) so NumPy/OpenCV/PyAV users don't hit `TypeError` on `memoryview`/`bytearray`.
   - Add unit tests in `py/moq-rs/tests/` covering `with decoded_frame:`, `with ContainerProducer(...)`, and `bytearray`/`memoryview` inputs to `video.Frame`.
3. **Python `musllinux` wheels & wheel-coverage docs (`.github/workflows/release-py-ffi.yml`, `doc/lib/py/index.md`)**:
   - Add `musllinux_1_2` targets (`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, matching `ubuntu-latest` / `ubuntu-24.04-arm`) to `.github/workflows/release-py-ffi.yml` if `PyO3/maturin-action` builds vendored OpenH264 cleanly in `musllinux_1_2` containers (verify via `workflow_dispatch` dry-run or local Docker check; if a target fails due to musl OpenH264/C++ constraints, document the exact blocker and keep the passing target(s)).
   - Document the exact prebuilt wheel matrix (`manylinux_2_28`, `musllinux` if added, `arm64` macOS, `x86_64` Windows) and sdist build prerequisites (`rustc`, C++ compiler for OpenH264) in `doc/lib/py/index.md` and `py/moq-rs/README.md`.
4. **Verification**:
   - Run `just py check`, `just py test`, Swift package manifest/build check (`just swift check` or macOS CI), `just test interop --all`, and `just ci`.

Public API: additive (`__enter__`/`__exit__` on Python `DecodedFrame` and `ContainerProducer`, `close()` on `ContainerProducer`, broadened `Buffer` acceptance on `video.Frame.data`, lowered Swift macOS deployment target `12.3` -> `12.0`). Wire: none.

## Related

- [Classify exported Go error sentinels in IsAuth, IsShutdown, and RetryOf](/quest/0.22.0/go-error-sentinel-classification.md) - sibling `0.22.0` Go error-helper bug fix
- [Expose standard hang::Catalog sections in-place on MoqCatalog in 0.23](/quest/0.23/ffi-catalog-standard-sections.md) - `0.23` FFI catalog section exposure
- [Zero-copy reads across moq-ffi](/quest/parked/ffi-zero-copy-reads.md) - deeper zero-copy buffer architecture across UniFFI
- [Native GPU surfaces and AEC in moq-ffi](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md) - Android/Linux/Windows hardware surfaces
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - consolidates C users onto `c/moq`
