# [XS] Pass /bigobj to MSVC for generated moq-c and moq-cpp bindings

## Goal

`moq-c` and `moq-cpp` compile cleanly under Windows MSVC without `C1128` by passing `$<$<CXX_COMPILER_ID:MSVC>:/bigobj>` in `c/moq/CMakeLists.txt`, `cpp/moq/CMakeLists.txt`, and `cpp/moq/cmake/moq-cpp-config.cmake.in`, verified on `windows` so `platform / Windows` and `Release FFI / C++ native input (x86_64-pc-windows-msvc)` pass.

Non-goals: splitting UniFFI-generated `moq.cpp` across multiple translation units or disabling C++ exceptions.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12363](https://github.com/moq-dev/moq/issues/12363) (active red Nightly release-check failure on `platform / Windows` and `Release FFI / C++ native input (x86_64-pc-windows-msvc)` in runs [49861876376](https://github.com/moq-dev/moq/actions/runs/49861876376/job/153648600156) and [49703796608](https://github.com/moq-dev/moq/actions/runs/49703796608/job/153107328336)).

The UniFFI-generated `moq.cpp` grew past MSVC's default COFF section limit (65,535 sections), failing `just c check` with `fatal error C1128: number of sections exceeded object file format limit: compile with /bigobj`. Both `c/moq` (which compiles `moq.cpp` into `moq-c`) and `cpp/moq` (both in-tree and installed via `find_package(moq-cpp)`, where downstream consumers compile `moq.cpp`) hit the same generated translation unit under MSVC.

Approach:
- Add `target_compile_options(moq-c PRIVATE $<$<CXX_COMPILER_ID:MSVC>:/bigobj>)` in `c/moq/CMakeLists.txt`.
- Add `target_compile_options(moq-cpp PRIVATE $<$<CXX_COMPILER_ID:MSVC>:/bigobj>)` in both `cpp/moq/CMakeLists.txt` and `cpp/moq/cmake/moq-cpp-config.cmake.in` (so installed `find_package(moq-cpp)` consumers on MSVC compile `moq.cpp` without manually adding `/bigobj`).
- Check whether `cpp/moq/cmake/moq-cpp.pc.in` or `sh/c/check.sh` / `sh/cpp/check.sh` needs any matching flag or test update.
- Verify `just c check` and `just cpp check` pass cleanly on the `windows` host (MSVC).

Public API: none. Wire: none.

## Hosts

- windows - verify `moq-c` and `moq-cpp` compilation under Windows MSVC

## Closes

- [#12363](https://github.com/moq-dev/moq/issues/12363)

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - includes `platform / Windows` and `Release FFI / C++ native input` as release-gating members
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - Nightly triage that reported this failure
