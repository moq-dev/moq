# [M] Shrink QUIC accept and handshake debug stack frames in moq-tokio and kuic

## Goal

Reduce debug stack usage on the `moq-tokio` and `kuic` QUIC accept/handshake path by boxing large awaited futures and breaking up large synchronous poll frames so `stack::debug_relay_load_and_run_fit_windows_stack` (`rs/moq-relay/tests/integration/stack.rs`) keeps ample headroom under the 1 MiB debug stack budget.

Non-goals: reducing `rind` ML-KEM encapsulation stack frames inside this repository (filed upstream at [kixel-ai/rind#2202](https://github.com/kixel-ai/rind/issues/2202); this quest does not block on `rind`).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12208](https://github.com/moq-dev/moq/issues/12208)): ✅ box large awaited frames in both `moq-tokio` and `kuic`, and track `rind`'s ML-KEM frames upstream in [kixel-ai/rind#2202](https://github.com/kixel-ai/rind/issues/2202) without blocking this quest on `rind` (rejected: `moq-tokio`-only; closing).

Baseline debug frame sizes measured on aarch64 Linux (`#12208`, after [moq-dev/moq#12177](https://github.com/moq-dev/moq/pull/12177)):
- `moq_tokio::quic::driver::endpoint::EndpointInner::accept`: 45,296 B
- `kuic::endpoint::Endpoint::finish_accept`: 43,024 B
- `moq_tokio::server::Server::accept_next::{closure#0}::{closure#5}`: 41,520 B
- `moq_tokio::server::Server::accept_next::{closure#0}`: 35,280 B
- `moq_tokio::server::within::<...>::{closure#0}`: 30,656 B
- `moq_tokio::quic::backend::accept::{closure#0}`: 27,008 B
- `kuic::connection::Conn::process_decrypted_packet`: 19,712 B
- `moq_tokio::server::Listener::accept::{closure#0}`: 16,912 B
- (Upstream reference: `rind` `mlkem768_vg::Encaps::encaps_with` 36,896–49,184 B + `EncapKey::encaps_mitigated` 23,856 B, tracked in [kixel-ai/rind#2202](https://github.com/kixel-ai/rind/issues/2202))

Guidance:

1. Apply the same method as [moq-dev/moq#12177](https://github.com/moq-dev/moq/pull/12177): construct large awaited futures in plain functions returning `Pin<Box<dyn Future<...>>>` (or `Box::pin`) so outer poll frames in `moq-tokio` (`server.rs`, `quic/backend.rs`, `quic/driver/endpoint.rs`) hold only pointers while serving, and avoid large by-value stack temporaries in `kuic::endpoint::Endpoint::finish_accept` and `kuic::connection::Conn::process_decrypted_packet`.
2. Measure before and after debug stack usage on `stack::debug_relay_load_and_run_fit_windows_stack` (`rs/moq-relay/tests/integration/stack.rs`, confirming both the reduced frame sizes and lower peak stack).
3. Per `rs/kuic/AGENTS.md`, run `nix develop --command just bench-kuic count` on an x86-64 Linux host and confirm no unnegotiated per-packet instruction regression from the `kuic` changes (and measure `one_path_layout` / `connection_size` if `Conn` layout changes).

Public API: none. Wire: none.

## Closes

- [#12208](https://github.com/moq-dev/moq/issues/12208)
