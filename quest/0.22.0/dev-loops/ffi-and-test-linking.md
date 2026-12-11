# [M] Single FFI dev build for every binding check

## Goal

Build `moq-ffi` once per `just check`/`just ci` run instead of twice: today `target/debug` holds the default `openh264` build (`staticlib` + `cdylib`, via `cargo build-ffi`) that kt, go, c, cpp, obs, and swift read, and `target/ffi-testing` holds the `testing,openh264` `cdylib` that py (maturin) and dart read.

Non-goals: changing release FFI packaging (`rs/moq-ffi/build.sh`, the Go mirror staticlibs, the C/C++ archives) or the linker ([adopt-swole-runner](/quest/0.22.0/dev-loops/adopt-swole-runner.md)).

## Plan

The test-binary half shipped in [#11279](https://github.com/moq-dev/moq/pull/11279): moq-auth's two integration tests link as one binary. Every other crate's separate test files stay apart on purpose: counting `#[global_allocator]`s, kio's unseeded-replay binary, moq-net's `send.rs` toolchain, moq-relay's mutated drills, and moq-gst, which no `just check` builds.

Measured on a 24-core Linux host with a warm mbx, after appending a unique comment to `rs/moq-ffi/src/lib.rs` (the scripts are in #11279):

| Build | 1-line `moq-ffi` edit, median of 5 (range) | Cold target directory |
| --- | --- | --- |
| `cargo build-ffi` (`staticlib` + `cdylib`) | 3.3 s wall (2.9 to 8.2), 4.8 s CPU | 13.9 s wall, 20.3 s CPU |
| `testing,openh264` `cdylib` | 2.2 s wall (2.2 to 6.9), 3.7 s CPU | 13.2 s wall, 19.1 s CPU |

So dropping one build saves about 4 s of CPU per warm run that selects lanes from both groups (mainly `rs/moq-ffi/` and `.cargo/config.toml` edits; a binding's own directory selects only its lane), about 20 s of CPU in a fresh worktree, and 2.2 GiB of disk per worktree. Wall barely moves: the two builds use separate target directories, so different lanes build them at once. `moq-ffi` compiles incrementally, so the edit costs seconds, and the debug `libmoq_ffi.a` is 592 MB.

Why the two builds cannot simply merge:

- `maturin develop` always passes `--crate-type cdylib` (maturin 1.16: "Setting crate_type to cdylib for Rust >= 1.64.0"), so py's build cannot be the `staticlib` + `cdylib` build.
- A second crate-type set in one target directory recompiles `moq-ffi` on every switch and relinks `libmoq_ffi.so` under the lanes reading it, while a second target directory recompiles every changed workspace crate (local crates build incrementally, which mbx neither caches nor shares).
- go, c, cpp, obs, and swift link the staticlib on purpose: go's `TestLink` and the c/cpp checks exist to prove the static link (cgo.go's system libraries, `rs/libmoq/native-libs/`, the installed static package through CMake and pkg-config) that the release artifacts ship.

## Waiting

- Maintainer: The two dev FFI builds cost about 4 s of CPU per warm binding run and 20 s of CPU plus 2.2 GiB of disk per fresh worktree; merging them trades away per-PR coverage. Which way?
  - Keep both builds and delete this quest (Recommended) - the saving is small against a multi-minute binding run, and each alternative loses a check the release artifacts rely on
  - Link go, c, cpp, obs, and swift dynamically in dev checks, as first planned - one `testing` `cdylib` for every lane, but the c/cpp packages need a dev-only shared mode (install, CMake config, pkg-config, rpath, macOS install names), swift's XCFramework a dylib slice, and static linking is then proven only by the release jobs
  - Replace py's `maturin develop` with bindgen plus a `.pth` over the shared build, and gate the test hooks on `debug_assertions` instead of the `testing` feature - one `staticlib` + `cdylib` build keeps static coverage, but maturin's packaging is then exercised only at release, and every debug build carries the test hooks and counting allocator

## Related

- [Adopt swole fast linker in moq](/quest/0.22.0/dev-loops/adopt-swole-runner.md) - cheaper links rather than fewer
- [Audit build and CI cost](/quest/m3/audit-cost.md) - tracks link and build CPU baselines
