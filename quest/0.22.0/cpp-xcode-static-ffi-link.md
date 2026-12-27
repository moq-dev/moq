# [S] Isolate static moq-ffi archive from metadata cdylib for Xcode builds

## Hosts

- macos - verify Xcode generator links `libmoq_ffi.a` statically via `otool -L`

## Goal

Isolate the static `moq_ffi` archive from the metadata cdylib in `cpp/moq/cmake/moq-ffi.cmake` (shared by `cpp/moq` and `c/moq`) so CMake's Xcode generator links `libmoq_ffi.a` statically for both cargo source builds and already-published `MOQ_FFI_DIR` tarballs, with a macOS check proving linked consumers do not depend on `libmoq_ffi.dylib`.

## Plan

Verified on `origin/main` from [#14350](https://github.com/moq-dev/moq/issues/14350):
- `cpp/moq/cmake/moq-ffi.cmake:51-72` (cargo `-P` script mode) stages both `${STATIC}` and `${DYNAMIC}` into the same `${OUT}` directory, and `:138-158` points `MOQ_FFI_LIB` and `MOQ_FFI_METADATA` into the same directory for both prebuilt `MOQ_FFI_DIR` (`${MOQ_FFI_DIR}/lib/`) and source builds (`${CMAKE_BINARY_DIR}/moq-ffi/`).
- `cpp/moq/CMakeLists.txt:57,67` and `c/moq/CMakeLists.txt:13,79,101` link `"${MOQ_FFI_LIB}"` and ship it via `install(FILES "${MOQ_FFI_LIB}" ...)`.
- CMake's Xcode generator rewrites `"${MOQ_FFI_LIB}"` into `-L<dir> -lmoq_ffi`; when `libmoq_ffi.dylib` sits beside `libmoq_ffi.a`, Apple `ld` prefers the dylib and downstream binaries (such as `obs-moq` using `moq-ffi-default-0.22.11-aarch64-apple-darwin`) embed the CI runner's dylib install name.

Approach:
1. **Separate static and metadata staging directories (`cpp/moq/cmake/moq-ffi.cmake`)**:
   - **Cargo source builds (`:51-72`, `:147-169`)**: stage `${_moq_ffi_static}` into `${_out}/static/` and `${_moq_ffi_dynamic}` into `${_out}/metadata/`, keeping the existing hard-link (atomic temp-link + rename) with `file(COPY_FILE ... ONLY_IF_DIFFERENT)` fallback, and never symlinks. Update `MOQ_FFI_LIB`, `MOQ_FFI_METADATA`, and `moq_ffi_cargo`'s `BYPRODUCTS` to those split paths.
   - **Prebuilt `MOQ_FFI_DIR` (`:115-145`)**: keep reading `${MOQ_FFI_DIR}/lib/${_moq_ffi_static}` and `${MOQ_FFI_DIR}/lib/${_moq_ffi_dynamic}` so already-published tarballs from `sh/cpp/ffi.py:44-47` (such as `0.22.11`) work unchanged. Stage `${_moq_ffi_static}` into a dylib-free directory `${CMAKE_BINARY_DIR}/moq-ffi/static/${_moq_ffi_static}` at configure time via hard-link (`file(CREATE_LINK ...)` with temp file + rename) falling back to `file(COPY_FILE ... ONLY_IF_DIFFERENT)` (never a symlink, so `install(FILES "${MOQ_FFI_LIB}" ...)` in `cpp/moq/CMakeLists.txt:67` and `c/moq/CMakeLists.txt:101` always installs a real archive). Point `MOQ_FFI_LIB` at the staged archive and keep `MOQ_FFI_METADATA` at `${MOQ_FFI_DIR}/lib/${_moq_ffi_dynamic}`. Ensure reconfiguring with a different `MOQ_FFI_DIR` replaces the staged file cleanly.
2. **Update existing staging check and add macOS `otool -L` verification (`sh/c/check.sh`, `sh/cpp/check.sh`)**:
   - Update the stub-cargo staging check in `sh/c/check.sh:104-144` to assert that `libmoq_ffi.a` lands in `${_out}/static/` and `libmoq_ffi.so` lands in `${_out}/metadata/`, with no shared library in `${_out}/static/`.
   - On macOS (`uname -s == Darwin`), add a check in `sh/cpp/check.sh` (and `sh/c/check.sh`) that builds an in-tree consumer with `MOQ_FFI_DIR` (and/or source build) using `-G Xcode` when `xcodebuild` is available (and checks linked binaries on macOS unconditionally) and asserts `otool -L` reports no `libmoq_ffi.dylib`.

Rejected alternatives:
- Repackaging `sh/cpp/ffi.py` tarballs into separate directories: breaks already-published `0.22.11` archives and does not fix cargo source builds.
- Passing raw `-Wl,` linker flags: brittle across generators and platforms, and breaks `install(FILES "${MOQ_FFI_LIB}")` semantics.

Public API / wire: none.

## Closes

- [#14350](https://github.com/moq-dev/moq/issues/14350)

## Related

- [Single-source moq-ffi Nix/CMake pinning, js/workspaces.json, and -wip ALPN policy](/quest/0.22.x/single-source-pinning-and-wip-alpn.md) - also edits `cpp/moq/cmake/moq-ffi.cmake`
