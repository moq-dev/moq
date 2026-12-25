# [M] Add poll_datagram_ready backpressure to transport::poll::Session for Kixel datagram flows

## Goal

Add an additive defaulted `poll_datagram_ready` method on `kixel_net::transport::poll::Session` (`rs/kixel-net/src/transport.rs`) backed by `kuic`'s outgoing datagram queue space (`Datagrams::send_buffer_space` in `rs/kuic/src/connection/datagram.rs`), and drive Kixel datagram flows round-robin only while the transport reports ready so one busy flow drops only its own oldest datagrams in its per-flow `[kixel] buffer` instead of filling the shared 1 MiB transport queue and delaying or dropping every other flow.

Non-goals: shrinking `kuic`'s shared datagram queue on Kixel links without a transport readiness API; breaking `transport::poll::Session` (`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes); changing wire framing.

## Plan

Decided 2026-12-25 (maintainer): ✅ add an additive defaulted `poll_datagram_ready` method on `transport::poll::Session` (defaulting to always ready; kuic-backed transports report ready only below a small queue threshold, exposing `send_buffer_space` outside `#[cfg(any(test, feature = "_fuzz"))]` in `rs/kuic/src/connection/datagram.rs:129-130`) (rejected: shrinking the shared datagram queue on Kixel links without an API).

### 1. Expose datagram queue readiness in `kuic` and `transport::poll::Session`

- **kuic (`rs/kuic/src/connection/datagram.rs:129-137`, `rs/kuic/src/connection/streams/schedule.rs:427`)**:
  - Expose `Datagrams::send_buffer_space(&self) -> usize` unconditionally (removing `#[cfg(any(test, feature = "_fuzz"))]` at `rs/kuic/src/connection/datagram.rs:129`) and add a wakeup hook so a waiter registered when the outgoing datagram queue is at or above threshold is woken once packets drain below it (or the connection closes).
- **Transport trait (`rs/kixel-net/src/transport.rs:508-520`)**:
  - Add an additive defaulted method `fn poll_datagram_ready(&self, waiter: &kio::Waiter) -> Poll<Result<(), Self::Error>>` on `kixel_net::transport::poll::Session` (re-exported by `moq-net`) returning `Poll::Ready(Ok(()))` by default so external and non-kuic transports stay source-compatible.
  - Forward `poll_datagram_ready` through `Boxed` / wrapper adapters (`rs/moq-net/src/transport/boxed.rs`, `rs/kixel-net/src/transport/memory.rs`) and implement it in kuic-backed transports (`moq-tokio`, `moq-uring`, `qmux`) so they report `Poll::Ready(Ok(()))` only while the outgoing datagram queue is below a small bounded threshold (documenting the threshold choice) and register `waiter` otherwise.

### 2. Apply backpressure and round-robin scheduling in Kixel datagram flows

- Update the Kixel datagram driver (introduced by [kixel-unicast-datagram.md](/quest/0.22.x/kixel-unicast-datagram.md)) to await `poll_datagram_ready` before pulling the next datagram from active flows, serving flows round-robin so datagrams wait in each flow's own bounded buffer and a saturated bulk flow drops only its own oldest packets without inflating latency or causing drops on quiet/interactive flows.
- Preserve existing `send_datagram` non-blocking semantics for MoQ datagram tracks and callers that do not poll readiness.

### 3. Tests, benchmarks, and verification

- Add unit and multi-flow tests proving that on a rate-limited link, one saturated datagram flow hits its own per-flow buffer limit while a sibling low-rate flow experiences low latency and zero cross-flow queue drops, and that connection loss wakes a parked `poll_datagram_ready` waiter cleanly.
- Re-run the `flow_load` benchmark under bufferbloat (swept over rate and flow count per `AGENTS.md`) and verify p99 latency drops well below the 270 ms / 1 MiB shared-queue ceiling observed in [#14108](https://github.com/moq-dev/moq/issues/14108).
- Run `just check`, `just api-diff --deny --changed=origin/main`, and `just test interop --all`.

Public API: additive defaulted `kixel_net::transport::poll::Session::poll_datagram_ready` (re-exported via `moq_net::transport::poll::Session`) and public `kuic::connection::Datagrams::send_buffer_space`. Wire: none.

## Required

- [Add Service::Datagram unicast forwarding to kixel-net and opt-in moq-relay](/quest/0.22.x/kixel-unicast-datagram.md) - introduces the Kixel datagram flow driver and per-flow buffers this quest hooks into

## Closes

- [#14108](https://github.com/moq-dev/moq/issues/14108)

## Related

- [Add zero-copy vectored send_datagram_buf to kixel-net and moq-net transport](/quest/0.22.x/datagram-zero-copy-slices.md) - touches the same `kixel_net::transport::poll::Session` trait
