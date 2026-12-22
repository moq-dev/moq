# [M] Send QUIC Retry under load on public listeners

## Goal

Under a spoofed-address flood, a public QUIC listener holds bounded handshake state and still admits clients that prove their address, with no extra round trip in normal operation.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12806](https://github.com/moq-dev/moq/issues/12806)):
- ✅ Send QUIC Retry under load on public listeners (rejected: always-on Retry, which adds a round trip to every connection; closing in favor of network-level DDoS protection).
- ✅ Reuse the existing 1,024 backlog as the bound: once 1,024 handshakes from unvalidated addresses are pending, a new unvalidated client gets a QUIC Retry instead of being dropped, and clients whose address is validated count against a separate 1,024 budget so spoofed traffic cannot crowd them out. Both `moq-tokio` and `moq-uring` behave the same, with no new public setting (rejected: measuring memory per handshake first; exposing a new configuration knob).
- Do not apply the cluster listener's per-source limit of 4 ([moq-dev/moq#12687](https://github.com/moq-dev/moq/pull/12687), `rs/moq-relay/src/cluster/listen.rs:155`) to public listeners: many legitimate users share one IP behind carrier NAT.

Why a cap without Retry is not enough: with the 30 s handshake timeout (`rs/moq-net/src/server.rs:23`), roughly 34 spoofed Initials per second fill all 1,024 slots and starve legitimate clients if excess Initials are dropped.

Guidance:

1. **Two-bucket admission (`unvalidated` and `validated`, each bounded by `backlog = 1024`)**:
   - Inspect `incoming.remote_address_validated()` (`rs/kuic/src/endpoint.rs:1881`; undecodable tokens fall back to unvalidated in `rs/kuic/src/token.rs:120-136`).
   - When unvalidated: admit while `unvalidated_pending + queued < backlog`; once full, respond with QUIC Retry (`rs/kuic/src/endpoint.rs:1075`, `Incoming::validate_address` in `rs/moq-tokio/src/quic/driver/incoming.rs:36-43`) instead of spawning or dropping.
   - When validated: admit while `validated_pending + queued < backlog`; once full, drop (`ignore`) so a validated client can retransmit without consuming extra state.
   - Including completed connections awaiting `accept()` (`queued`) in both checks preserves the existing `backlog` contract in `rs/moq-uring/tests/integration/endpoint.rs:585-657` (`the_backlog_bounds_pending_handshakes` and `the_backlog_bounds_queued_connections`) while guaranteeing spoofed Initials (which never complete a handshake) cannot enter `queued` or touch the validated bucket.
2. **`moq-tokio`**:
   - Bound public QUIC handshakes in `rs/moq-tokio/src/quic/backend.rs:1067-1086` (`accept_with_admission`) and `rs/moq-tokio/src/server.rs:326,677-683`, covering both multi-thread (`self.handshakes.spawn`) and single-thread/simulated (`self.accept.push`) paths.
   - Release the bucket permit when the QUIC handshake finishes or aborts (alongside `drop(pre_handshake)` at `rs/moq-tokio/src/server.rs:58`, or when the handshake future ends), keeping the cluster listener's `PreHandshakeAdmission` (`rs/moq-tokio/src/quic/backend.rs:812`) intact when `self.pre_handshake` is configured.
3. **`moq-uring`**:
   - Split pending handshake accounting in `rs/moq-uring/src/quic/driver/endpoint.rs:390-412` (`greet`) into unvalidated and validated counts against `self.backlog` (`rs/moq-uring/src/quic/endpoint.rs:46,88`), calling `self.endpoint.borrow_mut().retry(incoming, buf)` and `self.respond(...)` when the unvalidated bucket is full.
   - Check `server.max_incoming` (`rs/moq-uring/src/quic/driver/endpoint.rs:108`): keep `backlog == 0` refusing all handshakes, and ensure `kuic`'s `incoming_buffers` limit does not reject validated Initials while the unvalidated bucket is full (including when async handshake offload lands).
4. **Tests**:
   - Add deterministic tests for both `moq-tokio` and `moq-uring` proving:
     - Normal operation (under the unvalidated cap) completes with no Retry.
     - While the unvalidated budget is full of stalled/spoofed handshakes, a new unvalidated client receives a Retry and is admitted into the validated budget and completes its connection.
     - When the validated budget is also full, further validated attempts stay bounded rather than growing unboundedly.

Public API: none. Wire: none (standard RFC 9000 QUIC Retry).

## Closes

- [#12806](https://github.com/moq-dev/moq/issues/12806)

## Related

- [Offload server TLS handshakes off the moq-uring packet loop](/quest/0.24/uring-async-handshake.md) - modifies `greet()` in `rs/moq-uring/src/quic/driver/endpoint.rs` and must preserve the split unvalidated/validated backlog accounting
