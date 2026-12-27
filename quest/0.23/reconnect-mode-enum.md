# [M] Replace reconnect::Config.once with an explicit Mode enum

## Goal

`moq_net::reconnect::Config` replaces `once: bool` with an explicit `Mode { Once, Redial { backoff, goaway, restart } }` enum (and `Reconnect::new` takes `auth::Tokens` directly) across `moq-net`, `moq-tokio`, `moq-ffi` + active bindings (Python, C, C++; frozen Go, Swift, and Kotlin map their existing `Once`/`once` config onto `Mode` internally for compile compatibility), and `moq-cli`, making ignored `backoff`/`goaway`/`restart` options on one-shot connections (such as `moq fetch` / `moq publish`) unrepresentable.

Non-goals: changing reconnect runtime behavior.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10895](https://github.com/moq-dev/moq/issues/10895) (breaking public API half, placed in `0.23` for `phase = "breaking"`).

Decided 2026-12-06 (maintainer, `/quest-import` of [#10895](https://github.com/moq-dev/moq/issues/10895)): ✅ split the internal connection-layer cleanups into net-connection-cleanups and propagate the breaking `Mode` enum with full API parity across `moq-net`, `moq-tokio`, `libmoq`, `moq-ffi` + all retained bindings (Python, Go, Swift, Kotlin, C, C++), and `moq-cli` (rejected: Rust and CLI only leaving `libmoq`/`moq-ffi` with `once: bool`).

Decided 2026-12-21 (maintainer, repository audit): ✅ [`libmoq`](/quest/parked/c-retire.md) keeps its C API and maps it onto `Mode` internally, since 0.22 is its final line (rejected: exposing `Mode` there).

Amended 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ expose `Mode` across active bindings (`py/`, `cpp/`, `c/`), while frozen Go, Swift, and Kotlin keep their existing `Once`/`once` wrapper config and map it onto `Mode` internally for compile compatibility per `AGENTS.md`.

Steps:
- In `rs/moq-net/src/reconnect.rs`:
  - Replace `once: bool` + `backoff`/`goaway`/`restart` on `Config` with `pub enum Mode { Once, Redial { backoff: Backoff, goaway: Handover, restart: Restart } }`.
  - Move `healthy: Duration` out of `Backoff` (`reconnect.rs:105`) onto `Config` alongside `Config::timeout` (`reconnect.rs:194`) and `Config::pinned` (`reconnect.rs:201`) so one-shot connections keep their silent-version `Action::Established` uptime threshold (`reconnect.rs:699-709`), while `Backoff::timeout` (`reconnect.rs:115`) stays inside `Backoff` under `Mode::Redial`.
  - Change public `Reconnect::new` (`reconnect.rs:553`) to take `auth::Tokens` directly instead of `Option<auth::Tokens>` + `with_tokens` (so `presented` is always `Some` and the `Option` boilerplate disappears).
- Update the reconnect `klaw` checks in `rs/moq-tokio/src/connection/handover.rs`, `moq_tokio::Client`, `moq-ffi` + active binding wrappers (Python, C, C++), and `moq-cli` (`moq fetch` / `moq publish` reject reconnect-only flags instead of silently ignoring them); keep frozen Go, Swift, and Kotlin compiling by mapping their existing `Once`/`once` option onto `Mode` internally without adding a new `Mode` wrapper API there.
- Update `MIGRATE.md` entries for changed public APIs and run `just test interop --all`.

Public API: breaking across `moq-net`, `moq-tokio`, `moq-ffi`, active bindings (`py/`, `cpp/`, `c/`), and `moq-cli` (lands in `phase = "breaking"`; frozen Go, Swift, and Kotlin keep existing wrapper config mapped internally). Wire: none.

## Closes

- [#10895](https://github.com/moq-dev/moq/issues/10895)
