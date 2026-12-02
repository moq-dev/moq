# [S] Report idle timeout as unset in binding defaults

## Goal

`moq_client_defaults()` across `moq-ffi`, `libmoq`, and every binding wrapper reports the QUIC idle timeout as unset so saving the defaults back preserves each transport's own default (10 s for QUIC, 30 s for WebSocket fallback), while exposing per-transport effective default fields for UIs that display them.

Non-goals: changing the underlying QUIC or WebSocket default durations in `kuic` or `qmux`.

## Plan

Decided 2026-12-02 (maintainer, `/quest-run` on [moq-dev/moq#10288](https://github.com/moq-dev/moq/pull/10288) Decision 4, confirmed in `/quest-import` of [moq-dev/moq#10297](https://github.com/moq-dev/moq/issues/10297)): ✅ report the idle timeout as unset in the binding defaults and land before the `0.22.0` cut in `m2`, since `0.22.0` is the first release shipping [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130)'s single-value-for-all-transports behavior (rejected: keep reporting QUIC's 10 s and rely on per-UI value comparisons as OBS does).

Caused by:
- [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) - made a set `idle_timeout` govern both QUIC and WebSocket fallback, so a binding UI saving `moq_client_defaults()` back shortened WebSocket's 30 s default to 10 s (found by retroactive Codex review).

Steps:
- In `rs/moq-ffi/src/session.rs` (`moq_client_defaults()`), return `idle_timeout: None` and `idle_timeout_unlimited: false`; in `rs/libmoq/src/api.rs` (`moq_client_defaults()`), leave `has_quic_idle_timeout = false` and `quic_idle_timeout_us = 0` so saving the struct back keeps each transport's own default.
- Add per-transport default fields (QUIC and WebSocket effective idle timeouts) on the UniFFI record and C `moq_client_config` struct (or matching defaults record) so UIs can display effective values without setting the override.
- Update `moq-ffi`, `libmoq`, and every language binding and wrapper (`c`, `cpp`, `dart`, `go`, `kt`, `py`, `swift`) together.
- In OBS (`cpp/obs/src/moq-settings.cpp`), preserve existing user profiles where older OBS releases saved `quic_idle_timeout_ms = 10000` untouched: add an explicit transport-default selection (preserving `0` as unlimited), migrate the legacy saved default (`10000`) to it so existing profiles keep each transport's own default (10 s QUIC / 30 s WebSocket) instead of overriding WebSocket to 10 s, and display the new per-transport effective defaults from the library rather than relying on [moq-dev/moq#10174](https://github.com/moq-dev/moq/pull/10174)'s value comparison alone.
- Add unit tests verifying that passing `moq_client_defaults()` straight back leaves both QUIC and WebSocket fallback at their own defaults, that a legacy OBS profile storing `10000` still preserves per-transport defaults while `0` stays unlimited, and run `just test interop --all`.

Public API: breaking (`moq_client_defaults()` return value and new per-transport default fields in `moq-ffi`, `libmoq`, and all wrappers; PR title takes `!` and Impact carries the migration note). Wire: none.

## Closes

- [#10297](https://github.com/moq-dev/moq/issues/10297)
