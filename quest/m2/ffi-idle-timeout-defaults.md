# [S] Settle what the binding defaults report as the idle timeout

## Goal

A binding UI that reads `moq_client_defaults()` (UniFFI and the C API) and
saves them back gets documented, predictable idle timeouts on every transport,
settled before the `0.22.0` cut ships #10130's one-value-for-all behavior, so
the answer needs no breaking change later. Placed in m2 because the
recommended option changes what the defaults return and adds fields to a
UniFFI record and the C `moq_client_config` struct.

## Plan

Found by the retroactive Codex review of
[moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130), verified against
main at `a62650a98f`: `moq_client_defaults()` reports `quic.idle_timeout = 10s`
(`rs/moq-ffi/src/session.rs:316`, with the matching C path in
`rs/libmoq/src/api.rs`), and since #10130 a set value also applies to the
WebSocket fallback, whose own default is 30 s. The doc comment
(`session.rs:296-299`) admits that passing the defaults back changes behavior.
The fixing PR lists `- [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) - made a reported default apply to every transport, so a UI saving the defaults back shortens the WebSocket idle timeout (found by reviewer)` under `## Caused by`.

Public API: breaking under the recommended option (what `moq_client_defaults()` returns, plus per-transport default fields on the UniFFI record and C struct) in `moq-ffi`, `libmoq`, and every wrapper; none under the other. Wire: none.

## Waiting

- Maintainer: how should the binding defaults report the idle timeout, now that one set value covers every transport? This changes what UniFFI's and the C API's defaults return.
  - Report it unset (Recommended) - UniFFI's defaults return `idle_timeout: None` and C's `moq_client_defaults()` leaves `has_quic_idle_timeout = false` (a zero value with the flag set would disable the timeout), so saving them back keeps each transport's own default, and the OBS compare-by-value workaround ([moq-dev/moq#10174](https://github.com/moq-dev/moq/pull/10174)) can go. A UI that wants to show the effective values reads new per-transport default fields. Every binding and wrapper updates together.
  - Keep reporting QUIC's 10 s - document that saving the defaults back sets 10 s on the WebSocket fallback too, and leave each UI to compare by value as OBS does.
