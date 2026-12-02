# [S] Binding defaults leave the idle timeout unset

## Goal

A binding UI that reads `moq_client_defaults()` (UniFFI and the C API) and
saves them back keeps every transport at its own default idle timeout: the
WebSocket fallback stays at 30 s instead of taking QUIC's 10 s. The OBS
workaround that compares against the default by value
([moq-dev/moq#10174](https://github.com/moq-dev/moq/pull/10174)) can then go.

## Plan

Found by the retroactive Codex review of
[moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130), verified against
main at `a62650a98f`: `moq_client_defaults()` reports `quic.idle_timeout = 10s`
(`rs/moq-ffi/src/session.rs:316`, with the matching C path in
`rs/libmoq/src/api.rs`), and since #10130 a set value also applies to the
WebSocket fallback, whose own default is 30 s. The doc comment
(`session.rs:296-299`) admits that passing the defaults back changes behavior.
The fixing PR lists `- [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) - made a reported default apply to every transport, so a UI saving the defaults back shortens the WebSocket idle timeout (found by reviewer)` under `## Caused by`.

## Waiting

- Maintainer: how should the binding defaults report the idle timeout, now that one set value covers every transport? This changes what UniFFI's and the C API's defaults return.
  - Report it unset (Recommended) - `idle_timeout` in the defaults is `None`/0, so saving them back keeps each transport's own default; a UI that wants to show the effective values reads new per-transport default fields. Every binding and wrapper updates together.
  - Keep reporting QUIC's 10 s - document that saving the defaults back sets 10 s on the WebSocket fallback too, and leave each UI to compare by value as OBS does.
