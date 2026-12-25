# [S] Drop uncached C FFI rebuild and parallelize C++/Kotlin binding checks

## Goal

`check c` tests triple-named `CARGO_TARGET_DIR` handling without an uncached
30 s `moq-ffi` rebuild, `check cpp` runs its independent C++17/C++23/sample/
bench/pkg-config checks in parallel, and `c`/`cpp`/`go`/`kt` stop repeating
redundant `moq-ffi` and serial Gradle invocations.

## Plan

In live `release` queue run
([51702554323](https://github.com/moq-dev/moq/actions/runs/51702554323), warm
runner): `check c` took **72 s** (of which **30.31 s** was one uncached
`moq-ffi` rebuild at `sh/c/check.sh:98-101` because `mbx exec cmake` runs Cargo
uncached and the symlinked `$build/odd/aarch64-unknown-linux-gnu` path busts
Cargo fingerprints), `check cpp` took **63 s**, and `check kt` took **47 s**
(including two serial Gradle runs at `sh/kt/check.sh:57-60`).

Implementation:

1. **Replace the 30 s uncached `moq-ffi` rebuild in `sh/c/check.sh:98-101`**:
   - Test `cpp/moq/cmake/moq-ffi.cmake`'s triple-named `CARGO_TARGET_DIR`
     detection via a fast CMake configure/build probe using a stub `cargo`
     wrapper (or `-DMOQ_FFI_CARGO=<stub>`) that asserts the exact resolved
     artifact path and host-build behavior without invoking `rustc` (~0.05 s
     instead of 30.3 s).
2. **Parallelize independent post-install checks in `sh/cpp/check.sh:89-125`**:
   - After `cmake --install` populates `$prefix`, run the C++17 test build+run,
     C++23 test build+run, `doc-samples.cpp` compile, `moq/bench/main.cpp`
     compile, and `pkg-config` probe concurrently (keeping the `pkg-config`
     probe's link dependency on `test-17` ordered cleanly), collecting exit
     codes and logs without interleaving failures.
3. **Avoid redundant serial Gradle startup in `sh/kt/check.sh:57-60`**:
   - Combine or streamline the two serial Gradle invocations (`jvmTest` with
     `-Pmoqffi.version=0.0.0-dev` and `generatePomFile*` without the dev
     override), e.g., if `build.gradle.kts` isolates the `-Pmoqffi.version`
     substitution strictly to test configurations or accepts a task-scoped
     property so one Gradle invocation executes both cleanly while `check-poms.py`
     still proves no `0.0.0-dev` leaks into published POMs.
4. **Share one `cargo build-ffi` ahead of parallel binding checks**:
   - Ensure `c`, `cpp`, `go`, and `kt` do not queue behind 4 separate
     `cargo build-ffi` / `uniffi-bindgen` invocations when multiple binding
     modules run together in `sh/dispatch.sh` (verify Cargo's fingerprint fast
     path vs pre-building once or passing `MOQ_FFI_DIR` where safe).
5. **Verify**:
   - Measure `quest gate just c check`, `quest gate just cpp check`, and
     `quest gate just kt check` before and after.
   - Confirm `sh/c/check.sh`'s triple-named `CARGO_TARGET_DIR` test still fails
     when `moq-ffi.cmake` misclassifies a triple-named target dir, and run
     `just ci`.

Public API: none. Wire: none.
