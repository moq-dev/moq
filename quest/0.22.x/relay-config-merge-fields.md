# [XS] Preserve programmatic-only fields in moq-relay Config::merge

## Goal

Preserve every programmatic-only (`#[serde(skip)]`) field on `moq_relay::Config` (`listen.tls.{identity,require}`, `connect.tls.identity`, `listen.implementation`, `connect.implementation`, and `#[cfg(feature = "test-support")]` `decline_solicit`) across `Config::merge` when a config file is present, with a round-trip test, without changing `ietf` in `resolve()` or adding `#10667`'s `resolver`.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11126](https://github.com/moq-dev/moq/issues/11126). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped `moq-relay`.

Verified state on `main`:
- `rs/moq-relay/src/config.rs:316-336` calls `moq_tokio::cli::Merge::apply(self.clone())`, which round-trips through TOML when a config file is passed (`rs/moq-tokio/src/cli/merge.rs:60-67`) and zeroes every `#[serde(skip)]` field.
- Programmatic fields dropped on `main`: `listen.implementation` (`rs/moq-tokio/src/listen.rs:170`), `connect.implementation` (`connect.rs:602`), `listen.tls.identity` (`tls.rs:1272`), `listen.tls.require` (`tls.rs:1281`), `connect.tls.identity` (`tls.rs:492`), and `#[cfg(feature = "test-support")]` `decline_solicit` (`listen.rs:163`, `connect.rs:595`). (`ietf` is `#[cfg(feature = "_relay")]` and unconditionally overwritten to `true` in `Config::resolve` at `config.rs:424-425`, so it stays untouched.)
- Open breaking PR [moq-dev/moq#10667](https://github.com/moq-dev/moq/pull/10667) carries the TLS fields alongside its new `resolver` field; fixing all existing `#[serde(skip)]` fields on `main` now lets `#10667` rebase cleanly and carry only `resolver`.

Implementation guidance:
- Restore programmatic-only fields across the TOML merge in `Config::merge_into` (or via dedicated helper methods on `moq_tokio`'s `listen::Config` / `connect::Config` / `tls` configs so new `#[serde(skip)]` fields are caught cleanly).
- Add a unit test in `rs/moq-relay/src/config.rs` that populates every programmatic field on `Config`, merges an empty config file over it, and asserts every field survives.

Public API: none. Wire: none.

## Closes

- [#11126](https://github.com/moq-dev/moq/issues/11126)
