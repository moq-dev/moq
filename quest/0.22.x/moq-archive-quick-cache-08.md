# [XS] Upgrade moq-archive's weighted object cache to quick_cache 0.8

## Goal

`moq-archive` uses `quick_cache` 0.8 with verified eviction behavior and measured warm-cache and eviction replay performance.

## Plan

Follow-up from [moq-dev/moq#11817](https://github.com/moq-dev/moq/pull/11817): `quick_cache` 0.8 brings faster inserts and removals ([arthurprs/quick-cache#141](https://github.com/arthurprs/quick-cache/pull/141)) and requires Rust 1.95, which `moq-archive` now satisfies through the workspace 1.96 MSRV (`rust-version.workspace = true`). `quick_cache` is a private dependency (`rs/moq-archive/Cargo.toml:26`), so there is no public API change.

Steps:
- Upgrade `quick_cache` from `"0.7"` to `"0.8"` in `rs/moq-archive/Cargo.toml:26`, regenerate `Cargo.lock` and `rs/Cargo.nix` (`just rs cargo-nix`), and adapt `rs/moq-archive/src/consumer/mod.rs` and `rs/moq-archive/src/consumer/track.rs` for any internal API changes.
- Verify `consumer::Weight` (`rs/moq-archive/src/consumer/mod.rs:499-501`), eviction, repeated reads, and the zero-capacity path (`rs/moq-archive/src/consumer/track.rs:1075`) with the `moq-archive` test suite.
- Measure warm-cache and eviction replay before and after (using the same archive and reader workload via `rs/moq-archive/benches/archive_consumer.rs` or a repeatable benchmark) and record the comparison in the PR's `## Validation`.

Public API: none. Wire: none.

## Closes

- [#12066](https://github.com/moq-dev/moq/issues/12066)
