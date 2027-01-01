# [M] Polish Python FFI wrapper ergonomics and musllinux wheel coverage

## Goal

Eliminate high-friction Python SDK adoption papercuts without breaking any public API: add Python resource-lifecycle context managers and buffer-protocol video frame inputs, and expand Linux Python wheel coverage to `musllinux` (Alpine/musl containers) with accurate wheel documentation.

Non-goals: modifying frozen `swift/`, `kt/`, or `go/` wrappers (`AGENTS.md` restricts them to bug fixes and compile compatibility), documenting Python sdist builds (retired by [snek-ffi-v2](/quest/parked/snek-ffi-v2.md)), native Android/Linux/Windows GPU zero-copy video surfaces (tracked in [ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md)), UniFFI zero-copy read buffers (tracked in [ffi-zero-copy-reads](/quest/parked/ffi-zero-copy-reads.md)), `libmoq` retirement (tracked in [c-retire](/quest/parked/c-retire.md)), or `moq-auth` FFI bindings.

## Plan

Decided 2026-12-25 (maintainer, cross-language FFI parity audit): ✅ ship strictly additive Python ergonomic and wheel-coverage fixes without touching `cpp/moq/FFI_VERSION` (which intentionally pins the last published `moq-ffi` release for C/C++ release archives and is already validated by `release-c.yml`/`release-cpp.yml`).

Updated 2027-01-01 (maintainer, `/quest-plan` vision backlog audit): ✅ narrow scope strictly to active Python wrappers (`py/moq-rs`), dropping frozen `swift/` framework/macOS-floor edits (per `AGENTS.md`) and sdist documentation (superseded by [snek-ffi-v2](/quest/parked/snek-ffi-v2.md)).

Steps:

1. **Python context managers & buffer-protocol frame input (`py/moq-rs/moq/`)**:
   - Add `__enter__` / `__exit__` to `DecodedFrame` in `py/moq-rs/moq/video.py:34-70` (calling `close()` on exit so hardware decoder pools cannot silently stall on exception/GC delay) and update `doc/lib/py/` examples to use `with frame:`.
   - Add `close()` and `__enter__` / `__exit__` to `ContainerProducer` in `py/moq-rs/moq/media.py:276-298`.
   - Accept `bytes | bytearray | memoryview` (Python `Buffer` protocol, including NumPy contiguous views) on `video.Frame.data` / encoder write paths (converting via `bytes(...)` at the FFI boundary only when needed until [ffi-zero-copy-reads](/quest/parked/ffi-zero-copy-reads.md) lands) so NumPy/OpenCV/PyAV users don't hit `TypeError` on `memoryview`/`bytearray`.
   - Add unit tests in `py/moq-rs/tests/` covering `with decoded_frame:`, `with ContainerProducer(...)`, and `bytearray`/`memoryview` inputs to `video.Frame`.
2. **Python `musllinux` wheels & wheel-coverage docs (`.github/workflows/release-py-ffi.yml`, `doc/lib/py/index.md`)**:
   - Add `musllinux_1_2` targets (`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, matching `ubuntu-latest` / `ubuntu-24.04-arm`) to `.github/workflows/release-py-ffi.yml` if `PyO3/maturin-action` builds cleanly in `musllinux_1_2` containers (verify via `workflow_dispatch` dry-run or local Docker check; if a target fails due to musl OpenH264/C++ constraints, document the exact blocker and keep the passing target(s)).
   - Document the exact prebuilt wheel matrix (`manylinux_2_28`, `musllinux` if added, `arm64` macOS, `x86_64` Windows) in `doc/lib/py/index.md` and `py/moq-rs/README.md`.
3. **Verification**:
   - Run `just py check`, `just py pytest`, `just test interop --all`, and `just ci`.

Public API: additive (`__enter__`/`__exit__` on Python `DecodedFrame` and `ContainerProducer`, `close()` on `ContainerProducer`, broadened `Buffer` acceptance on `video.Frame.data`). Wire: none.

## Related

- [Zero-copy reads across moq-ffi](/quest/parked/ffi-zero-copy-reads.md) - deeper zero-copy buffer architecture across UniFFI
- [Native GPU surfaces and AEC in moq-ffi](/quest/parked/ffi-surfaces-and-aec.md) - Android/Linux/Windows hardware surfaces
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - consolidates C users onto `c/moq`
