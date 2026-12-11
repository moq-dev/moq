# [XS] Gate moq-video's declared_reorder test helper to the NVENC test that uses it

## Goal

`moq-video`'s test build compiles on macOS and Windows under `build.warnings` denied, so `just ci` and `just check` reach `test rs` there again.

## Plan

[moq-dev/moq#11178](https://github.com/moq-dev/moq/pull/11178) added `test_util::declared_reorder` (`rs/moq-video/src/encode/backend/mod.rs`), used only by the NVENC test in `encode/backend/nvenc.rs`, which builds only on `all(target_os = "linux", feature = "nvidia")`. Elsewhere it is dead code, and the denied `dead_code` warning fails the whole workspace test build. Linux CI enables `nvidia` by default, so it never sees this. Found while running `just ci` for [moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666) on macOS. Gate the helper with the same `#[cfg(all(target_os = "linux", feature = "nvidia"))]` (checked locally: the test build then compiles and `test rs` runs), or move it into `nvenc.rs`'s test module if nothing else needs it.

Either change selects `moq-cli`'s tests, so on macOS it can't pass the pre-push `just ci` until [moq-cli tests crash or time out under the kio lock-order checker](/quest/0.22.0/moq-cli-tests-crash-under-full-run.md) lands, or a maintainer approves pushing it past them.
