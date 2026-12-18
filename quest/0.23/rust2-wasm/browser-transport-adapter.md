# [M] Wire browser WebTransport, WebSocket, and fetch adapters onto rust2-web-transport

## Goal

Implement a `wasm32-wasip1` browser runtime adapter (the browser counterpart of `moq-tokio`) on top of `rust2-web-transport` (zero `wasm-bindgen`): a thin `kixel-net::transport::poll::Session` adapter over `rust2-web-transport`'s poll-native `WebTransport`, a `qmux::transport::Transport` adapter over `rust2-web-transport`'s `WebSocket`, and a browser dialer that drives `moq-net::Reconnect`'s `Attempt`s using `rust2-web-transport`'s `fetch` certificate-hash retrieval and WebTransport/WebSocket fallback while keeping `rs/moq-net/src/reconnect.rs` strictly sans-IO.

Non-goals: adding browser I/O or `rust2-web-transport` dependencies into `rs/moq-net`, shipping npm packages or retiring `js/` packages (handled by [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), introducing `wasm-bindgen` or `web-sys`, or exposing protocol-version branching outside `moq-net`.

## Plan

Implementation:

1. **WebTransport adapter (`kixel-net::transport::poll::Session`):**
   - Wrap `rust2-web-transport`'s poll-native `WebTransport` in a thin `kixel-net::transport::poll::Session` implementation (mapping unidirectional/bidirectional streams, datagrams, negotiated subprotocol/address, close codes, and `kio::Waiter` wakeups).
2. **WebSocket/QMux adapter (`qmux::transport::Transport`):**
   - Wrap `rust2-web-transport`'s `WebSocket` in a `qmux::transport::Transport` implementation (framing complete QMux binary messages, write backpressure, graceful close, and error conversion into `qmux::Error`) so browser WebSocket fallback drives `qmux::Session`/`Driver` directly without `tokio-tungstenite`.
3. **Browser dialer driving `moq-net::Reconnect` (browser counterpart of `moq-tokio`'s `connection.rs`):**
   - Keep `rs/moq-net/src/reconnect.rs` strictly sans-IO (`Reconnect` stays a pure poll state machine with no `rust2-web-transport` dependency).
   - Build the browser connection/dialer layer (alongside the adapters above, outside `rs/moq-net`) that drives `Reconnect`'s `Attempt`s via `rust2-web-transport`'s `fetch` (for certificate-hash retrieval) and WebTransport/WebSocket dial fallback, reporting results back via `Reconnect::connected` / `Reconnect::failed` / `Reconnect::fallback` just as `moq-tokio` does on native targets.
4. **Verification:**
   - Verify the browser adapter compiles cleanly under the `wasm32-wasip1` check added in [wasm32-wasip1-crate-prep](/quest/0.22.x/wasm32-wasip1-crate-prep.md) while `rs/moq-net` stays transport- and runtime-free.
   - Prove WebTransport, WebSocket/QMux, certificate-hash `fetch`, and reconnect/GOAWAY flows end-to-end against a native `moq-relay` in headless Chromium and Firefox.

Public API: additive browser transport/dialer adapter crate or module (`wasm32-wasip1`), leaving `rs/moq-net` sans-IO. Wire: none.

## Waiting

- kixel-ai/rust2: `quest/m0/web/host-transport.md` ships `rust2-web-transport` (poll-native `WebTransport`, `WebSocket`, and `fetch` over `rust2-web-host`). Check that `quest/m0/web/host-transport.md` is deleted in `kixel-ai/rust2` and the crate is available at the pinned revision/release.

## Required

- [Prepare Phase 1 moq crates for wasm32-wasip1](/quest/0.22.x/wasm32-wasip1-crate-prep.md) - Phase 1 crates and pluggable `qmux::transport::Transport` build on `wasm32-wasip1`

## Related

- [#12466](https://github.com/moq-dev/moq/issues/12466) - tracking issue for `rust2-wasm` browser cutover
