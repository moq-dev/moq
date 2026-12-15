# [S] Expose a public manual TLS reload trigger in moq-crypto

## Goal

`moq-crypto` exposes a first-class public manual reload source/trigger alongside OS file watching that drives production `Watcher` and the live TLS reload targets built from `Listen` (`Serve`) and `Connect` (`rustls::ClientConfig` / server-cert verifier) deterministically without registering OS watches, reports when each reload attempt finishes (including invalid inputs), isolates independent instances, stops callbacks when the standalone `Watcher` or last live TLS reload target is dropped, and keeps `moq-crypto` QUIC-free.

Non-goals: removing OS filesystem watching (`notify`), adding QUIC dependencies to `moq-crypto`, or gating the manual trigger behind `test-support`.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11962](https://github.com/moq-dev/moq/issues/11962)): ✅ first-class public manual reload API usable by both embedders (e.g. `SIGHUP`/admin-driven rotation) and integration tests, placed in `0.22.0` for its test-velocity payoff eliminating flaky delayed macOS FSEvents integration tests (rejected: `test-support` feature-gated test hook).

Guidance:

1. **Design the manual reload API (`rs/moq-crypto/src/tls/watch.rs`, `rs/moq-crypto/src/tls/mod.rs`)**:
   - Introduce a small, cloneable handle/source pair (e.g. `Reload` / `Reloader` or `Watcher::manual()` / `ReloadTrigger`, following `moq-crypto`'s short module-scoped naming) that can drive standalone `Watcher` callbacks and the live reload targets built from `Listen` and `Connect` without registering `notify::RecommendedWatcher`.
   - Triggering a reload invokes the exact same production reload closure that `watch::watch` runs (reading the configured cert/key/trust-root paths, validating them, swapping on success, and retaining the last good value on invalid input) and completes only after every registered callback finishes its reload attempt, including when the replacement file is invalid so callers never race or sleep waiting for completion.
   - **Registration lifetime and cycle safety**: `Listen` and `Connect` (`rs/moq-crypto/src/tls/mod.rs:451, 1267`) are cloneable config structs that callers can drop immediately after calling `Listen::load` (`Serve`, which owns `Serving._reload` at `:1593, 1639`) or building a `rustls::ClientConfig` (whose verifier owns its watcher at `:796`). Tie registration lifetime strictly to the live `Serve` / built `rustls::ClientConfig` (and standalone `Watcher`), NEVER to dropping the `Listen`/`Connect` config struct. Pass the manual reload source by reference / method argument (or strip it from the `config.clone()` captured inside `Reload::spawn` at `:2333`, holding only a weak/non-owning registration handle inside the live target) so the trigger callback can never form an `Arc` cycle through `Listen` that leaks a dead listener.
   - Keep the manual reload API usable regardless of the `watch` feature (or cleanly layered so non-`watch` builds stay minimal and `moq-crypto`'s dependency graph stays QUIC-free; verify `Cargo.toml` dependencies).
2. **Wire into `Listen` and `Connect` (`rs/moq-crypto/src/tls/mod.rs`)**:
   - Add additive loading/wiring methods on `Listen` and `Connect` (taking the manual reload source/trigger by reference or non-cyclic registration) so callers can opt out of private OS watches and drive identity/trust-root reloads deterministically on the resulting `Serve` / `rustls::ClientConfig` while default OS-watched behavior stays unchanged.
3. **Tests**:
   - Add deterministic unit/integration tests in `rs/moq-crypto/src/tls/` covering standalone `Watcher`, `Serve` (loaded from `Listen`), and client configs (built from `Connect`) with manual reloads:
     - Dropping the `Listen` / `Connect` config struct after building still allows subsequent manual triggers to rotate the live `Serve` / client config.
     - Successful certificate and trust-root rotation observed on the next handshake immediately after trigger returns.
     - Invalid replacement retained: trigger completes deterministically, last-good cert/roots stay active.
     - Recovery on the next valid replacement + trigger.
     - Drop isolation: dropping a standalone `Watcher`, `Serve` (and any `ServerConfig` holding its resolver), or built `ClientConfig` unregisters its callback (no `Arc` leak) so subsequent triggers do not invoke dropped targets or affect sibling instances.
   - Keep existing real filesystem (`notify`) coverage intact on Linux.
   - Run `just api-diff --deny rust` and `just rs features` (verify `moq-crypto` with and without `watch` feature and no QUIC deps).

Public API: additive manual reload handle/source and builder wiring on `Watcher`, `Listen`, and `Connect` in `moq-crypto`. Wire: none.

## Closes

- [#11962](https://github.com/moq-dev/moq/issues/11962)
