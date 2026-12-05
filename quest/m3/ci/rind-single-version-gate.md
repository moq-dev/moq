# [XS] Gate Cargo.lock changes that resolve more than one rind version

## Goal

Fail `sh/rs/crypto.py` (which `just check` already runs on `Cargo.lock` changes) when `cargo metadata` resolves more than one `rind` version in the workspace graph, so fat-LTO release builds never break with duplicate `global_asm!` symbols.

## Plan

- Seen on [moq-dev/moq#10551](https://github.com/moq-dev/moq/pull/10551), where `rind 0.4` and `rind 0.5` both linked in debug builds and passed `just ci`, then failed `cargo build --release -p moq-relay` with 484 duplicate symbol errors under `lto = "fat"`.
- Extend `sh/rs/crypto.py` to check `cargo metadata` (or `cargo tree`) and fail with a clear message if more than one distinct `rind` version is present.
- Add a unit test for the new check.

## Closes

- [#10724](https://github.com/moq-dev/moq/issues/10724)
