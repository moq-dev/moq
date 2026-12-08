# [XS] Preserve programmatic-only fields in moq-relay Config::merge

## Goal

Preserve every programmatic-only (`#[serde(skip)]`) field on `moq_relay::Config` (`listen.tls.{identity,require}`, `connect.tls.identity`, `listen.implementation`, `connect.implementation`, `connect.backoff.healthy`, shared `quic.congestion_control` when `CongestionControl::Custom(..)`, and `#[cfg(feature = "test-support")]` `decline_solicit`) across `Config::merge` when a config file is present, with a round-trip test, without changing `ietf` in `resolve()` or adding `#10667`'s `resolver`.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11126](https://github.com/moq-dev/moq/issues/11126). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped `moq-relay`.

Verified state on `main`:
- `rs/moq-relay/src/config.rs:316-336` calls `moq_tokio::cli::Merge::apply(self.clone())`, which round-trips through TOML when a config file is passed (`rs/moq-tokio/src/cli/merge.rs:60-67`) and zeroes every `#[serde(skip)]` field (and fails serialization if a `#[serde(skip)]` enum variant like `CongestionControl::Custom` is set).
- Programmatic fields dropped or broken on `main`: `listen.implementation` (`rs/moq-tokio/src/listen.rs:170`), `connect.implementation` (`connect.rs:602`), `connect.backoff.healthy` (`rs/moq-tokio/src/connection.rs:134-136`), shared `quic.congestion_control` (`rs/moq-relay/src/config.rs:55-59`, `rs/moq-tokio/src/quic.rs:121-122, 379-381`) holding `CongestionControl::Custom(Arc<dyn kongest::Factory + Send + Sync>)`, `listen.tls.identity` (`tls.rs:1272`), `listen.tls.require` (`tls.rs:1281`), `connect.tls.identity` (`tls.rs:492`), and `#[cfg(feature = "test-support")]` `decline_solicit` (`listen.rs:163`, `connect.rs:595`). (`ietf` is `#[cfg(feature = "_relay")]` and unconditionally overwritten to `true` in `Config::resolve` at `config.rs:424-425`, so it stays untouched.)
- Open breaking PR [moq-dev/moq#10667](https://github.com/moq-dev/moq/pull/10667) carries the TLS fields alongside its new `resolver` field; fixing all existing `#[serde(skip)]` fields on `main` now lets `#10667` rebase cleanly and carry only `resolver`.

Implementation guidance:
- Audit every `#[serde(skip)]` field and variant reachable from `moq_relay::Config`.
- Take `CongestionControl::Custom(..)` out of `self.quic.congestion_control` before TOML serialization in `Config::merge_into` (replacing it with `None` so serialization succeeds) and restore it afterward only if the merged config supplied no replacement `quic.congestion_control`, while restoring all other programmatic-only fields (`listen.tls.{identity,require}`, `connect.tls.identity`, `listen.implementation`, `connect.implementation`, `connect.backoff.healthy`, and `decline_solicit`) across the TOML merge (or via dedicated helper methods on `moq_tokio`'s config structs so future `#[serde(skip)]` fields are caught cleanly).
- Add a unit test in `rs/moq-relay/src/config.rs` that populates every programmatic field on `Config` (including `connect.backoff.healthy` and `quic.congestion_control = Some(CongestionControl::Custom(..))`) and merges an empty config file over it, asserting every field survives (and that an explicit `quic.congestion_control` in the config file still overrides `Custom`).

Public API: none. Wire: none.

## Closes

- [#11126](https://github.com/moq-dev/moq/issues/11126)
