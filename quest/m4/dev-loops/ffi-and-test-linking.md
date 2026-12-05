# [M] Single cdylib FFI dev build and consolidated Rust integration test binaries

## Goal

Cut uncached Rust linking time during `just check` and `just ci` by linking `moq-ffi` once as a `cdylib` (dropping `libmoq_ffi.a` staticlib archiving and the second `target/ffi-testing` build during dev/check runs) and consolidating multi-file `rs/*/tests/*.rs` integration test targets into one `tests/integration/main.rs` binary per crate.

Non-goals: changing release FFI staticlib packaging (`just rs package-ffi`, Go mirror staticlibs, or `libmoq.a` release artifacts); changing the linker itself (tracked via `kixel-ai/swole` + [adopt-swole-runner](/quest/m4/dev-loops/adopt-swole-runner.md)).

## Plan

Baseline (2026-11-28 audit, [compile-time-audit.json](https://github.com/moq-dev/moq/blob/cb98f74a00/.github/compile-time-audit.json)):

- Final binary/cdylib/staticlib linking is uncached by `mbx` and accounts for ~50% of every warm incremental Rust build (`10.8 to 13.3 s` of `22.0 to 25.0 s` unit-seconds).
- On `rs/moq-ffi/` or workspace-wide edits, `just check`/`just ci` compiles and links `moq-ffi` twice into separate target directories (`target/debug` with `openh264` building both `cdylib` and huge `staticlib` `libmoq_ffi.a`, plus `target/ffi-testing` with `testing,openh264` for `py` and `dart`).
- Crates with multiple top-level `rs/<crate>/tests/*.rs` files link a separate Rust test binary per file, multiplying uncached link cost.

Approach:

1. **Single `cdylib`-only FFI dev build**:
   - Audit every staticlib (`libmoq_ffi.a`) consumer in dev checks (`sh/swift/check.sh`, `sh/go/stage.sh`, `sh/cpp/ffi.py`, and `sh/c/`) and switch them to link dynamically against `libmoq_ffi.so`/`libmoq_ffi.dylib` in dev/check lanes (or keep `.a` strictly scoped to any lane that cannot link dynamically), while keeping full staticlib archiving in release packaging scripts (`rs/moq-ffi/build.sh`, `rs/libmoq/build.sh`).
   - Audit why `py` and `dart` require a separate `testing` feature build (`target/ffi-testing`): unify testing hooks behind runtime/env or a single dev feature set if safe (keeping release builds clean of test hooks), so `just ci` links `libmoq_ffi` once instead of twice.
2. **Consolidate integration test binaries**:
   - Audit every `rs/*/tests/*.rs` crate with more than one top-level test binary (leaving crates that already use a single `tests/integration/main.rs` untouched, and keeping tests with distinct `required-features` separate so default checks don't over-compile).
   - Merge sibling `tests/*.rs` files into a single `tests/integration/main.rs` module tree per crate so Cargo links 1 binary per crate instead of N.
3. **Verify**: Measure before and after wall time, link time, and `mbx` hit rate on (a) a 1-line `moq-ffi` edit (`just check`) and (b) a workspace test compile (`cargo nextest run --no-run`), and verify full test count parity across all binding checks (`py`, `go`, `kt`, `c`, `cpp`, `dart`, and `swift` on macOS).

Public API: none. Wire: none.

## Related

- [Adopt swole's fast linker and test runner, and quest's cached polyglot checks](/quest/m4/dev-loops/adopt-swole-runner.md) - adds `mold`/`lld` on top of fewer link invocations
- [Audit build and CI cost](/quest/m3/audit-cost.md) - tracks link and build CPU baselines
