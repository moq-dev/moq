# [M] Build Go FFI for windows/amd64 with MinGW GNU toolchain

## Goal

`moq.dev/moq-ffi`'s `windows/amd64` module links cleanly under cgo's default MinGW GCC toolchain and passes `Link (windows/amd64)` in `.github/workflows/release-go-ffi.yml` without `allow-failure`.

Non-goals: switching C/C++/Python/Kotlin Windows builds off MSVC, shipping a `moq_ffi.dll` + `.dll.a`, or dropping `windows/amd64` from Go FFI.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12345](https://github.com/moq-dev/moq/issues/12345)): ✅ add an `x86_64-pc-windows-gnu` static archive build for Go FFI (keeping MSVC for C/C++/Python/Kotlin), update Go packaging and Windows cgo link flags, and drop `allow-failure` on `Link (windows/amd64)` in `release-go-ffi.yml` once [PR #12327](https://github.com/moq-dev/moq/pull/12327) lands (rejected: shipping `moq_ffi.dll` + `.dll.a`, dropping `windows/amd64` from Go FFI).

Today `moq.dev/moq-ffi` bundles the MSVC-built `moq_ffi.lib` (`x86_64-pc-windows-msvc`), which cgo's default MinGW GCC toolchain on Windows cannot link against MSVC C++ objects (such as OpenH264). [PR #12327](https://github.com/moq-dev/moq/pull/12327) adds per-platform lib modules and `Link (windows/amd64)` (`just go link-test`) with `allow-failure` until this lands.

Approach:
- Add an `x86_64-pc-windows-gnu` target build for Go in `.github/workflows/release-ffi.yml` / `.github/workflows/release-shared-ffi.yml` and `.github/workflows/release-go-ffi.yml` (keeping `x86_64-pc-windows-msvc` intact for C, C++, Python, and Kotlin consumers), verifying `rs/moq-ffi/build.sh` builds and packages `libmoq_ffi.a` under the GNU toolchain (including vendored C++ OpenH264).
- Update `sh/go/package-ffi.sh`, `sh/go/stage.sh`, and `go/ffi/lib/windows_amd64/` to consume the `x86_64-pc-windows-gnu` static archive (`libmoq_ffi.a`) and list the GNU/MinGW runtime libraries needed on the cgo link line (for example `-lstdc++` / Windows system libs verified by the real link).
- Drop `allow-failure` from `Link (windows/amd64)` in `.github/workflows/release-go-ffi.yml` and update `sh/gh/ffi.test.*` / packaging tests accordingly.
- Verify on a Windows host (`just go link-test` and a `release-go-ffi.yml` dry run) that `Link (windows/amd64)` compiles and links cleanly under cgo's default MinGW GCC.

Public API: none. Wire: none.

## Closes

- [#12345](https://github.com/moq-dev/moq/issues/12345)
