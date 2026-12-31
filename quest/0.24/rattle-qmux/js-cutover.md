# [M] Cut js/qmux over to rattle/qmux wasm32 and delete hand-written TypeScript protocol mirror

## Goal

Replace the hand-written ~3,500-LOC TypeScript QMux protocol implementation (`js/qmux/src/*`) with a thin TypeScript WebSocket/WebTransport shell over `rattle/qmux` compiled to `wasm32` via `snek`, preserving `@moq/qmux`'s public API and passing the full `js/qmux` unit suite and cross-language interop suite (`just test interop --all`).

Non-goals: changing QMux wire formats; cutting `rs/qmux` over (handled in [rs-cutover.md](/quest/0.24/rattle-qmux/rs-cutover.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ cut `js/qmux` over to `rattle/qmux` (`wasm32`) in `0.24` and delete the hand-written TS protocol mirror once [core.md](/quest/0.24/rattle-qmux/core.md) is proved.

### Steps

1. **Wire `snek` `wasm32` build & npm packaging for `js/qmux`:**
   - Follow the `wasm32` build and npm-tarball packaging pattern established in [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md) (and [moq-auth-rattle/js-cutover.md](/quest/0.24/moq-auth-rattle/js-cutover.md)) so published `@moq/qmux` tarballs are self-contained and offline-buildable.
2. **Replace `js/qmux/src/*` protocol state machines with a thin shell over `rattle/qmux`:**
   - Keep only browser/JS transport I/O (`WebSocket`, `ReadableStream`/`WritableStream`, timers, public TypeScript types) in `js/qmux/src/`, delegating all framing, flow control, stream limits, `RESET_STREAM_AT`, `QX_PING`, and datagram validation to `rattle/qmux`.
   - Delete the superseded hand-written TS protocol implementation files.
3. **Verify:**
   - Run `just js fast qmux`, `just test interop --all`, `just api-diff --deny` (unless `0.24` intentionally opens a breaking phase), and `just ci`.

Public API: none (preserving `@moq/qmux` surface). Wire: none.

## Role

- advice - Rattle `wasm32` integration and JS cutover

## Required

- [Build and prove rattle/qmux sans-IO core in Rattle MIR](/quest/0.24/rattle-qmux/core.md) - provides the proved Rattle core this cutover consumes

## Related

- [Cut rs/qmux over to rattle/qmux and delete hand-written kuic::connection::mux](/quest/0.24/rattle-qmux/rs-cutover.md) - Rust counterpart completing single-source QMux
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - establishes the `snek` `wasm32` JS packaging pattern
- [Fix moq-uring handshake errors, single-segment GSO, port-0 drops, kuic-sock panics, and qmux parity](/quest/0.22.0/uring-and-kuic-sock-udp-fixes.md) - earlier `js/qmux` drift bugs permanently eliminated here

## Hosts

- linux - `snek` `wasm32` emission and full interop verification run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
