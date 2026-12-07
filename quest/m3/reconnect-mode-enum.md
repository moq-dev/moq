# [M] Replace reconnect::Config.once with an explicit Mode enum

## Goal

`moq_net::reconnect::Config` replaces `once: bool` with an explicit `Mode { Once, Redial { backoff, goaway, restart } }` enum across `moq-net`, `moq-tokio`, `libmoq`, `moq-ffi` + all 6 bindings, and `moq-cli`, making ignored `backoff`/`goaway`/`restart` options on one-shot connections (such as `moq fetch` / `moq publish`) unrepresentable.

Non-goals: changing reconnect runtime behavior.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10895](https://github.com/moq-dev/moq/issues/10895) (breaking public API half, staying in `m3` for `phase = "api"`).

Decided 2026-12-06 (maintainer, `/quest-import` of [#10895](https://github.com/moq-dev/moq/issues/10895)): ✅ split the 4 internal connection-layer cleanups into [net-connection-cleanups](/quest/m3/net-connection-cleanups.md) and propagate the breaking `Mode` enum with full API parity across `moq-net`, `moq-tokio`, `libmoq`, `moq-ffi` + all 6 bindings, and `moq-cli` (rejected: Rust and CLI only leaving `libmoq`/`moq-ffi` with `once: bool`).

Steps:
- Replace `once: bool` + `backoff`/`goaway`/`restart` in `rs/moq-net/src/reconnect.rs` with `pub enum Mode { Once, Redial { backoff: Backoff, goaway: Handover, restart: Restart } }`, keeping `timeout`, `healthy`, and `pinned` outside the enum (mirroring JS [moq-dev/moq#10881](https://github.com/moq-dev/moq/pull/10881)).
- Update `verify-reconnect` (or its `kla` replacement), `moq_tokio::Client`, `libmoq`, `moq-ffi` + Python/Swift/Kotlin/Dart/C/C++ wrappers, and `moq-cli` (`moq fetch` / `moq publish` reject reconnect-only flags instead of silently ignoring them).
- Update `MIGRATE.md` entries and run `just test interop --all`.

Public API: breaking across `moq-net`, `moq-tokio`, `libmoq`, `moq-ffi`, all bindings, and `moq-cli` (lands in `phase = "api"`). Wire: none.

## Required

- [Clean up moq-net session and reconnect internal state](/quest/m3/net-connection-cleanups.md) - lands the internal cleanups after [moq-dev/moq#10777](https://github.com/moq-dev/moq/pull/10777)

## Closes

- [#10895](https://github.com/moq-dev/moq/issues/10895)
