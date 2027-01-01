# [M] moq-uring relays support preferred_address and QUIC-LB forwarding

## Goal

A `moq-relay` running on `runtime.io_uring` supports `listen.preferred_v4`,
`listen.preferred_v6`, `listen.lb.id`, and `[listen.lb.forward]` with the same
deployment behavior as the `moq-tokio` runtime, so production `io_uring` relays
can sit behind an anycast address or VIP and serve cross-family paths (such as
IPv6-only cellular alongside IPv4 Wi-Fi) without falling back to tokio.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan`): ✅ add `preferred_address` and
`lb.id` + `lb.forward` parity to `moq-uring` for full production relay parity
(rejected: leaving `io_uring` limited to single-family unicast addresses).

Currently `rs/moq-relay/src/uring.rs` refuses `listen.preferred_v4`,
`listen.preferred_v6`, and `listen.lb.id` because `moq-uring` workers always
issue shard-steered connection IDs via `kuic-sock::shard` (`SO_ATTACH_REUSEPORT_CBPF`
reading DCID byte 0) and lack `lb.forward` packet forwarding and
`preferred_address` wiring.

Recommended design:

- **Combined QUIC-LB + worker shard steering**: `kuic-sock::shard`'s default
  cBPF filter checks DCID byte 3 for `SHARD_MARKER` (`0x18`,
  `rs/kuic/src/cid_generator.rs`) to distinguish QUIC short headers from SRT
  data packets sharing the port. That fixed byte-3 marker breaks when combined
  with QUIC-LB server IDs of 2 bytes (where `1 + server_id.len() == 3` collides
  with the shard byte) or 3+ bytes (where byte 3 is a fixed server ID byte that
  may not set `0x18`). Instead, when `listen.lb.id` is configured, teach
  `kuic-sock::shard`'s cBPF filter to recognize QUIC-LB short headers by
  matching the constant QUIC-LB config byte (byte 0) and server ID bytes
  (`bytes[1..1 + server_id.len()]`), require `nonce >= 1`, and read the worker
  shard byte from the first nonce byte at offset `1 + server_id.len()`. Packets
  matching our config byte and server ID steer to `nonce[0] % count`; QUIC-LB
  packets carrying another server ID route to the forwarding path; non-QUIC/SRT
  packets hash by source address and port as today. Update the CID generator so
  both path 0 and extra multipath CIDs stamp the same QUIC-LB server ID and
  worker shard byte cleanly for both `moq-uring` and multi-worker `moq-tokio`.
- **`[listen.lb.forward]` on `moq-uring`**: wire the QUIC-LB peer-forwarding
  socket (`listen.lb.forward.{bind,key,peers}`) into `moq-uring`'s worker
  demux/dispatch so packets whose DCID names another server ID forward to that
  peer, and forwarded packets arriving from a peer dispatch by shard byte to
  the owning local worker (preserving the original remote address and egress
  path so direct-server-return replies go from the shared address).
- **`preferred_address` on `moq-uring`**: wire `routing.preferred_v4` and
  `routing.preferred_v6` into `moq-uring`'s `kuic::server::Config`, ensuring
  the `preferred_address` CID carries the same server ID / worker shard byte
  and that packets arriving on both the initial and preferred addresses reach
  the owning worker.
- Remove the `bind_refuses_preferred_addresses` and `listen.lb.id` refusal
  checks in `rs/moq-relay/src/uring.rs`, and replace them with tests proving:
  1. `kuic-sock::shard` cBPF unit tests cover offset `0` (non-LB) and QUIC-LB
     server IDs of 1, 2, and 3+ bytes, including short/malformed packets and
     SRT coexistence.
  2. An `io_uring` relay advertises `preferred_v4`/`preferred_v6` and accepts
     traffic on both addresses across multiple workers (including extra
     multipath paths if [relay-accept](/quest/0.23.x/quic-multipath/relay-accept.md)
     has landed).
  3. Two multi-worker `io_uring` relays behind one address with
     `[listen.lb.forward]` forward misplaced packets (including migrated and
     extra-path tuples) to the owning server and worker without dropping the
     session.
- Update `doc/bin/relay/config.md` to remove the `io_uring` exclusion for
  `preferred_v4`/`preferred_v6` and `listen.lb.*`.

Public API: strictly semver-additive (lifts startup refusals on `io_uring`
relays). Wire: none (standard QUIC-LB plaintext CID layout and RFC 9000
`preferred_address`).

## Hosts

- linux - `moq-uring` and `SO_ATTACH_REUSEPORT_CBPF` require Linux 6.12+

## Related

- [Relays accept QUIC multipath on tokio and io_uring](/quest/0.23.x/quic-multipath/relay-accept.md) - multipath CIDs inherit the same server ID and shard steering
- [moq-tokio and moq publish open extra paths on Linux](/quest/0.23.x/quic-multipath/client-linux.md) - exercises multipath over `lb.forward` and `preferred_address`
