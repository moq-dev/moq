# [XS] Log through moq_tokio::Log in moq-gst

## Goal

`moq-gst`'s `plugin_init` installs `moq_tokio::Log::default().init()` (ignoring any already-installed subscriber error) with `moq-tokio`'s `env-filter` feature enabled, so the GStreamer plugin shares `moq-tokio`'s log escaping and target caps instead of maintaining its own `tracing_subscriber::FmtSubscriber`.

Non-goals: routing `moq-gst` tracing events into GStreamer's debug log (`GST_DEBUG`), or combining this change with control-character escaping in `moq-tokio` ([#13192](https://github.com/moq-dev/moq/issues/13192)).

## Plan

Imported 2026-12-22 from [#13193](https://github.com/moq-dev/moq/issues/13193).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13193](https://github.com/moq-dev/moq/issues/13193)): ✅ switch `rs/moq-gst/src/lib.rs` to `moq_tokio::Log::default().init()` (ignoring error) with `moq-tokio`'s `env-filter` feature enabled (workspace dep turns defaults off; without it span filters in `RUST_LOG` fail) and moving `tracing-subscriber` to dev-dependencies, keeping `rs/moq-gst/tests/subscriber.rs` green (rejected: combining into [#13192](https://github.com/moq-dev/moq/issues/13192); closing [#13193](https://github.com/moq-dev/moq/issues/13193)).

Verified locations on `origin/main` (`792f1317d2`):

- `Cargo.toml:166`: workspace dependency `moq-tokio = { version = "0.22.3", path = "rs/moq-tokio", default-features = false }`, so `env-filter` is off unless explicitly enabled by a crate.
- `rs/moq-tokio/Cargo.toml:44`: `env-filter = ["tracing-subscriber/env-filter"]`. Without it, `moq_tokio::Log::init` uses `Targets` (`rs/moq-tokio/src/log.rs:101-130`), which rejects span/field directives in `RUST_LOG`.
- `rs/moq-gst/Cargo.toml:30,33`: depends on `moq-tokio = { workspace = true }` (no `env-filter`) and `tracing-subscriber = { workspace = true, features = ["env-filter"] }` in `[dependencies]`.
- `rs/moq-gst/src/lib.rs:29-54`: `plugin_init` builds its own `EnvFilter` and `tracing_subscriber::FmtSubscriber` on stderr and calls `let _ = tracing::subscriber::set_global_default(logger);`.
- `rs/moq-gst/tests/subscriber.rs:6-13`: `registers_under_a_host_subscriber` uses `tracing_subscriber::FmtSubscriber::new()` directly to verify plugin registration succeeds when the host process already installed a subscriber.

Implementation steps:

1. **Update `rs/moq-gst/Cargo.toml`**:
   - Enable `features = ["env-filter"]` on `moq-tokio = { workspace = true, features = ["env-filter"] }`.
   - Move `tracing-subscriber` from `[dependencies]` to `[dev-dependencies]` (needed only by `rs/moq-gst/tests/subscriber.rs`; check whether `env-filter` is still needed on the dev-dependency and drop unused features).
2. **Switch `plugin_init` in `rs/moq-gst/src/lib.rs`**:
   - Replace the manual `EnvFilter` / `FmtSubscriber` setup with `let _ = moq_tokio::Log::default().init();`, removing the unused `LevelFilter` and `EnvFilter` imports.
   - Note in a brief comment or doc note that `moq_tokio::Log::init` uses `try_init`, which may also install a `log` crate bridge in the host process when no subscriber is already set (acceptable since the error is ignored if the host already installed one).

Verification:

- Run `moq-gst` tests, specifically `rs/moq-gst/tests/subscriber.rs` (`registers_under_a_host_subscriber`), and verify a `RUST_LOG` span/field filter works with `plugin_init` (no `env-filter` feature error).
- Verify `rs/moq-gst` builds cleanly without `tracing-subscriber` in `[dependencies]`.
- Run `just check`.

Public API: none (plugin initialization now uses `moq_tokio::Log` with its caps and escaping; `try_init` may install a `log` bridge when no host subscriber is present). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13190](https://github.com/moq-dev/moq/pull/13190) to merge (adds newline escaping to `moq_tokio::Log`)

## Closes

- [#13193](https://github.com/moq-dev/moq/issues/13193)

## Related

- [Escape terminal control characters in moq-tokio log fields](/quest/0.22.x/moq-tokio-log-escape-controls.md) - `moq-gst` inherits control-character escaping automatically through `moq_tokio::Log`
