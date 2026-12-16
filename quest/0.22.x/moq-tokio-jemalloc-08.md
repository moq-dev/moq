# [S] Upgrade moq-tokio's jemalloc allocator and profiling controls to 0.8

## Goal

`moq-tokio`'s optional `jemalloc` feature runs on `tikv-jemallocator` and `tikv-jemalloc-ctl` 0.8 with on-demand SIGUSR1 profiling preserved and removes the workspace's sole remaining unmaintained `paste` (`RUSTSEC-2024-0436`) ignore.

## Plan

Follow-up from [moq-dev/moq#11817](https://github.com/moq-dev/moq/pull/11817): [tikv/jemallocator v0.8.0](https://github.com/tikv/jemallocator/releases/tag/0.8.0) drops the unmaintained `paste` proc-macro dependency that currently requires `RUSTSEC-2024-0436` in `deny.toml:15`.

Steps:
- Upgrade `tikv-jemallocator` and `tikv-jemalloc-ctl` from `"0.7"` to `"0.8"` in `rs/moq-tokio/Cargo.toml:76-77` and regenerate `Cargo.lock` and `rs/Cargo.nix`.
- Adapt `rs/moq-tokio/src/jemalloc.rs` to 0.8's profiling and raw control APIs while keeping the public `Allocator`, `run`, and `run_with_workers` APIs and first-SIGUSR1 sampling startup behavior unchanged.
- Check bundled jemalloc 5.4 build settings and the shared `jemallocLib` C build in `nix/crates.nix:38,166-206` (`hardeningDisable = [ "fortify" ]` and `JEMALLOC_OVERRIDE`).
- Confirm `paste` has no remaining consumer in the workspace graph (`cargo tree -i paste`), then remove `RUSTSEC-2024-0436` from `deny.toml:13-15`.
- Verify with `just rs check`, `moq-tokio` SIGUSR1 tests with `--features jemalloc`, `just rs audit` (`cargo deny check`), and a Nix relay build (`nix build .#moq-relay`).

Public API: none. Wire: none.

## Closes

- [#12067](https://github.com/moq-dev/moq/issues/12067)
