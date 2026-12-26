# [S] Add opt-in JSON log format to moq-tokio::Log

## Goal

Add an optional JSON output format (`--log-format text|json`, env `MOQ_LOG_FORMAT`, TOML `log.format`, defaulting to `text`) to `moq_tokio::Log` behind an opt-in `json` Cargo feature enabled by `moq-relay` and `moq-cli`, nesting event fields under `fields` and preserving `CAPS`, `hides_camera_urls`, and terminal control-character escaping (including DEL and C1 controls such as `U+009B`).

Non-goals: flattening event fields to the top level (which collides with `timestamp` on events like `rs/moq-mux/src/container/fmp4/import.rs:1669`), enabling the `json` dependency unconditionally in `moq-ffi`, or adding JSON formatting on Android (where logs route to `logcat`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14092](https://github.com/moq-dev/moq/issues/14092)): ✅ nest event fields under `fields` (avoiding collisions with `timestamp` like `rs/moq-mux/src/container/fmp4/import.rs:1669`) and gate behind an opt-in `json` Cargo feature enabled by `moq-relay` and `moq-cli` (rejected: flattened top-level fields or unconditional dependency).

Verified state on `main`:
- `rs/moq-tokio/src/log.rs:18-30, 86-114`: `Log` (`#[non_exhaustive]`) currently configures only `level` (`--log-level` / `MOQ_LOG_LEVEL` / `log.level`) and formats to `stderr` via `OneLine` + `EscapedFields` (or `tracing_android::layer` on Android) under `self.filter(rust_log)?` (`CAPS` + `RUST_LOG`) and `FilterFn::new(hides_camera_urls)`.
- `rs/moq-tokio/src/log.rs:236-264`: `OneLine` escapes control characters (including DEL `0x7f` and C1 controls like `U+009B` via `c.is_control()`), preserving [moq-dev/moq#13349](https://github.com/moq-dev/moq/pull/13349)'s guarantee against terminal escape injection; standard RFC 8259 JSON escaping only escapes `U+0000..=U+001F` and leaves DEL (`0x7f`) and C1 (`U+0080..=U+009F`) unescaped unless handled explicitly.
- `rs/moq-mux/src/container/fmp4/import.rs:1669`: emits `tracing::debug!(timestamp = ?at, ...)`, proving top-level flattened JSON would collide with `timestamp`.
- `rs/moq-tokio/Cargo.toml:16-50`, `rs/moq-relay/Cargo.toml:66`, `rs/moq-cli/Cargo.toml:108`: `moq-tokio` already gates binary-only features (`env-filter`, `toml`, `watch`) so `moq-ffi` stays small.
- `doc/bin/relay/config.md:250-255`: documents `[log]`.

Implementation guidance:
- **Feature & CLI/env/TOML (`rs/moq-tokio/Cargo.toml`, `rs/moq-tokio/src/log.rs`, `rs/moq-relay/Cargo.toml`, `rs/moq-cli/Cargo.toml`)**:
  - Add an opt-in `json = ["tracing-subscriber/json"]` Cargo feature to `moq-tokio` (not in `default` if `moq-ffi`/library consumers don't want `serde_json` pulled in, or enabled explicitly by `moq-relay` and `moq-cli`; check `default` in `rs/moq-tokio/Cargo.toml` and keep `moq-ffi` free of it).
  - Add `LogFormat` (`Text` default, `Json` when `json` feature is enabled, or always in the enum with a clear startup error if `Json` is selected without the feature; pick the cleanest additive shape under `just api-diff --deny` and `usage-rs`) and `pub format: LogFormat` on `Log`, wired to `--log-format`, `MOQ_LOG_FORMAT`, and `log.format`.
- **Formatting & safety (`rs/moq-tokio/src/log.rs`)**:
  - Emit single-line JSON with nested `fields` (no `flatten_event(true)`), current span fields, and no ANSI escapes, while keeping `Log::filter` (`CAPS`) and `hides_camera_urls` identical to `text` mode.
  - Escape DEL (`\x7f`) and C1 control characters (`U+0080..=U+009F`, including `U+009B`) as `\u007f` / `\u009b` in JSON output so `#13349`'s terminal-injection protection holds in JSON mode too.
  - On Android (`cfg(target_os = "android")`), return an explicit error when `format == LogFormat::Json` (fail loud per engineering rules, since Android logs go to `logcat` rather than `stderr`).
- **Tests & docs**:
  - Add unit tests in `rs/moq-tokio/src/log.rs` verifying valid single-line JSON, nested `fields` (including an event carrying a `timestamp` field), `CAPS` filtering, `hides_camera_urls`, DEL and `U+009B` escaping, and Android error behavior.
  - Update `doc/bin/relay/config.md` (`[log]`) and run `just api-diff --deny --changed=origin/main`.

Public API: additive (`LogFormat` and `Log.format` in `moq-tokio`; `--log-format` / `MOQ_LOG_FORMAT` / `log.format` in `moq-relay` and `moq-cli`). Wire: none.

## Closes

- [#14092](https://github.com/moq-dev/moq/issues/14092)

## Related

- [Expose a bounded host log stream in moq-ffi and all retained bindings](/quest/0.22.x/ffi-host-log-stream.md) - complementary `moq_tokio::Log` custom-layer work for FFI embedders
