# [XS] Cache Cargo aliases in mbx when .cargo/config.toml has include

## Goal

Wait for a fixed `mbx` release across our dev hosts and CI runners, delete `sh/build-ffi.sh` ([moq-dev/moq#15180](https://github.com/moq-dev/moq/pull/15180)'s workaround), and restore cached `cargo build-ffi` invocations across scripts and CMake so scripted and manual `cargo build-ffi`, `cargo moq`, and `cargo ndk ... build-ffi` builds hit the cache.

## Plan

Keep [moq-dev/moq#15180](https://github.com/moq-dev/moq/pull/15180)'s explicit alias-expansion workaround (`sh/build-ffi.sh` and `cpp/moq/cmake/moq-ffi.cmake:40-48`) until a fixed `mbx` version is released and installed across all dev hosts and CI runners (Linux, macOS, and Windows).

Once fixed upstream and rolled out across hosts and runners:

1. Verify with `.cargo/config.toml:2` (`include = [{ path = "host.toml", optional = true }]`) intact that `cargo build-ffi` establishes an `mbx[cache]` session and hits cached actions on Linux, macOS, and Windows.
2. Delete `sh/build-ffi.sh`, remove the `sh/build-ffi.sh` note from `.cargo/config.toml:17`, and remove its helper test from `sh/rs/config.test.py:51-76`.
3. Restore `cargo build-ffi` in `cpp/moq/cmake/moq-ffi.cmake:40-48`, `sh/api-diff/ffi.sh:105`, `sh/c/check.sh:80`, `sh/cpp/check.sh:90`, `sh/go/stage.sh:117`, `sh/kt/generate.sh:48`, `sh/sanitize.sh:61`, `sh/swift/check.sh:68`, and `test/interop/clients/swift/build.sh:25`.
4. Remove `sh/build-ffi.sh` from path selectors and tests (`sh/api-diff/scope.py:53`, `sh/api-diff/scope.test.py:119`, `sh/dispatch.d/ffi.sh:23-35`, `sh/dispatch-query.test.py:1104`, and `quest.toml`).
5. Run `just gh test` and `just ci`.

Public API: none. Wire: none.

Reported upstream as [jdx/mr-boxington#1479](https://github.com/jdx/mr-boxington/discussions/1479) (from [moq-dev/moq#15211](https://github.com/moq-dev/moq/issues/15211)).

## Waiting

- jdx/mr-boxington: answer [discussion 1479](https://github.com/jdx/mr-boxington/discussions/1479) and release an `mbx` version that caches Cargo aliases when `.cargo/config.toml` has `include` (or warns loudly if uncached) and roll it out across our dev hosts and CI runners. Check that `cargo build-ffi` prints an `mbx[cache]` session line and hits the cache with `.cargo/config.toml`'s `include` intact on Linux, macOS, and Windows.

## Closes

- [#15211](https://github.com/moq-dev/moq/issues/15211)
