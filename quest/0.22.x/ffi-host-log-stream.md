# [M] Expose a bounded host log stream in moq-ffi and all retained bindings

## Goal

Give embedded GUI and application hosts (such as `obs-moq` on Windows and macOS where `stderr` is discarded, plus Swift, Kotlin, Python, Go, C++, and C embedders) a safe, bounded pull handle (`moq_log_subscribe` / `MoqLog`) to read Rust `tracing` events and forward them into host logging (`blog()`, `os_log`, Android `logcat`, Python `logging`, Go `slog`) without synchronous FFI callbacks, re-entry deadlocks, or leaking redacted camera URLs.

Non-goals: introducing a synchronous UniFFI `callback_interface` (`MoqLogCallback::log`); breaking or removing `moq_log_level(level)`; editing downstream repos (`moq-dev/obs`, `moq-dev/studio`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation & dep trims): ✅ expose a bounded pull handle (`MoqLog` / `moq_log_subscribe(level)` with `async fn next(&self) -> Option<MoqLogRecord>`, dropping oldest records and reporting the dropped count on overflow) layered onto an additive `moq_tokio::Log` custom-layer hook, mirrored across `moq-ffi` and all retained bindings (Python, Go, Swift, Kotlin, C++, C) (rejected: synchronous UniFFI `callback_interface` callback sink; dropping `#14074`).

Amended (maintainer, [#14255](https://github.com/moq-dev/moq/pull/14255)): the bindings log errors by default from the moment their runtime starts, and `moq_log_subscribe` replaces that default as `moq_log_level` does, whether it runs before or after the start (rejected: folding the default into this quest).

Verified state on `main`:
- `rs/moq-ffi/src/log.rs:1-64`: `State` tracks who set the level. `init_default` installs errors-only logging when the runtime starts, and the app's one `moq_log_level(level)` call replaces it, both writing only to `stderr` (or `logcat` on Android); `rs/moq-ffi/src/` uses zero `callback_interface` traits (handles + async methods throughout).
- `rs/moq-tokio/src/log.rs:122-131`: `Log::subscriber(rust_log, output)` already composes `self.filter(rust_log)?` (`CAPS` + `RUST_LOG`), `FilterFn::new(hides_camera_urls)`, and a pluggable `Layer<Filtered>`, while `OneLine` / `EscapedFields` (`rs/moq-tokio/src/log.rs:218-329`) escape control characters.
- Retained bindings currently wrapping `moq_log_level`: `py/moq-rs/moq/log.py`, `go/wrapper/types.go:131`, `swift/Sources/Moq/Log.swift:5`, `kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Log.kt:4`, plus generated `cpp/moq/` and `c/moq/` (`uniffi.toml` strips `Moq`/`moq_` prefixes).

Steps:

1. **Additive hook in `rs/moq-tokio/src/log.rs`**:
   - Expose an additive method on `moq_tokio::Log` (for example `init_with_layer<L>(layer: L)` or a structured-record subscriber helper) that installs `self.subscriber(rust_log.as_deref(), output)` so `moq-ffi` reuses `CAPS`, `RUST_LOG` validation, `hides_camera_urls`, and the same control-character escaping guarantees without duplicating filter logic.
2. **Bounded pull handle in `rs/moq-ffi/src/log.rs`**:
   - Define `MoqLogRecord` (`#[derive(uniffi::Record)]`) carrying `level: String` (or a small `MoqLogLevel` enum if cleaner across all 6 bindings; check `rs/moq-ffi/AGENTS.md` and keep names consistent with `moq_log_level`), `target: String`, `message: String` (single-line control-escaped), and `dropped: u64` (number of oldest records evicted since the previous delivered record when the consumer falls behind).
   - Define `MoqLog` (`#[derive(uniffi::Object)]`) backed by a fixed-capacity ring buffer + `kio`/channel wake (evicting oldest entries on overflow without ever blocking a tracing emitter or growing unboundedly), exposing `pub async fn next(&self) -> Option<MoqLogRecord>` and `pub fn close(&self)` (plus `Drop` cleanup so closing stops buffering).
   - Export `pub fn moq_log_subscribe(level: String) -> Result<Arc<MoqLog>, MoqError>`, sharing `State` with `moq_log_level`: the app picks one of the two, once (`MoqError::Log` after that, and a failed pick leaves the state as it was). A pick after the default must also move the output from `stderr` to the ring buffer, so the default installs an output that can switch; `moq_tokio::LogHandle` changes only the level.
   - Add Rust unit tests in `rs/moq-ffi` covering record delivery, `CAPS` / `hides_camera_urls` filtering, control-character escaping, bounded ring overflow (`dropped > 0` without blocking), `close()` terminating `next()` with `None`, replacing the default before and after the runtime starts, and rejecting a second pick after either call.
3. **Update every retained binding and wrapper together (`AGENTS.md` Cross-Package Sync & `quest context uniffi`)**:
   - **Python**: regenerate `py/moq-ffi` re-exports; add `log_subscribe` / `Log` / `LogRecord` to `py/moq-rs/moq/log.py` and `py/moq-rs/moq/__init__.py` (`__all__`), with a test in `py/moq-rs/tests/`.
   - **Go**: regenerate Go FFI bindings and wrap `LogSubscribe` / `Log` / `LogRecord` in `go/wrapper/` with a test.
   - **Swift**: regenerate Swift bindings and wrap `logSubscribe` / `Log` / `LogRecord` in `swift/Sources/Moq/Log.swift` with a test.
   - **Kotlin**: regenerate Kotlin bindings and wrap `logSubscribe` / `Log` / `LogRecord` in `kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Log.kt` with a test.
   - **C++ & C**: verify generated `moq::log_subscribe` / `moq::Log` (`cpp/moq`) and `moq_log_subscribe` / `moq_log_*` (`c/moq`) build cleanly and exercise `moq_log_subscribe` in `c/moq/test/probe.c` / `cpp/moq/test/`.
4. **Verify**: run `just api-diff --deny --changed=origin/main` (strictly additive), `just test interop --all` (required for `moq-ffi` changes), binding checks (`just py check`, `just go check`, `just kt check`, `just cpp check`, `just c check`, and Swift where available), and `just ci`.
5. **Downstream follow-up**: once shipped, file a follow-up issue in `moq-dev/obs` to switch `obs-moq` from `moq::log_level` to `moq::log_subscribe` forwarding into `blog()`.

Public API: additive (custom-layer hook on `moq_tokio::Log`; `moq_log_subscribe`, `MoqLog`, and `MoqLogRecord` in `moq-ffi` mirrored across Python, Go, Swift, Kotlin, C++, and C bindings). Wire: none.

## Closes

- [#14074](https://github.com/moq-dev/moq/issues/14074)
