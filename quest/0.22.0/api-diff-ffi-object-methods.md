# [S] Read a new method on a UniFFI object as an addition in the FFI API diff

## Goal

`just api-diff ffi` reads a method added to an existing UniFFI object (such as `static std::shared_ptr<CongestionControl> kbr();` in `moq-ffi.hpp`) as an addition, not a break, while a new field of a C struct in `moq.h`, a changed signature, and a method added to a foreign-implemented trait still read as breaks. Today every such addition fails `--deny`, so Nightly's `api-diff` fails on `main` (run `48674357925`, `moq-ffi (UniFFI)` against `0.22.2`) and, once `main`'s merge queue gates on the API diff, every group changing `rs/moq-ffi` is refused.

## Plan

Found by [moq-dev/moq#11336](https://github.com/moq-dev/moq/pull/11336), which gates `main`'s merge queue on the diff.

- In `sh/api-diff/breaks.awk`, for `lang == "ffi"`, treat an added member function declaration (a name followed by `(`, not a `(*` function-pointer field) inside an existing C++ `struct`/`class` as an addition, keeping C struct fields and anything inside a foreign-trait declaration a break.
- Cover both in `sh/api-diff/breaks.test.sh`, including the `kbr()` case and a C function-pointer field that must still break.

## Waiting

- Maintainer: Is a method added to an existing UniFFI object an addition during the additive phase? Kotlin and Swift also emit an `…Interface` protocol per object, which only code implementing it by hand (not supported) would break on.
  - Addition (Recommended) - callers in every language keep compiling; only foreign traits, which users implement, stay breaks
  - Break - keeps the current rule, so new FFI object methods wait for the breaking phase and fail Nightly and the queue until then
