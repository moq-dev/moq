# [L] kuic's endpoint routes connection IDs and reset tokens per path

## Goal

kuic's `Endpoint` keeps connection IDs and stateless reset tokens per path
of a connection, routes a datagram for a non-zero path's connection ID to
its connection, and frees a path's records when the connection retires it
or drains. Connections still use path 0 alone, so routing, the wire, and
the public API are unchanged, and `Endpoint::handle`'s path-0 lookup gets
no slower.

## Plan

Split out of [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)
(see [the epic](/quest/m3/quic-multipath/README.md)). Lift from its head
`540565525`:

- `shared.rs`: the rare events boxed in `ConnectionEventInner::Other`
  (decided on PR 9897, superseding the protocol quest's earlier plan to
  return other paths' datagrams outside the event: extension events stay
  inside the opaque `ConnectionEvent`, which stays a two-variant enum as on
  `main`: path 0's datagram inline, everything else boxed), `EndpointEventInner`'s events carrying a path ID,
  `RetirePath`, and `IssuedCid::path`.
- `endpoint.rs`: `other_paths`, `path_meta`, the inline path-0 fast path in
  `handle` with its cold `undecodable` and `handle_rest`, the per-path arms
  of `handle_event`, `send_new_identifiers`, `new_path_cid`, `unused_cid`
  and `cids_full` covering both maps, `ConnectionIndex`'s path maps, and the
  reset-token table mapping `(remote address, reset token)` to `(connection handle, path ID)`, since a stateless reset that arrives without a usable destination CID carries only those two, with the per-path record used for cleanup.
- `connection/mod.rs`: path 0 on the events it emits, and a cold
  `handle_other`.

Stay with the protocol: `connect`'s `max_paths` check, `start_accept`
clearing `initial_max_path_id` for an empty source connection ID, and
`Transmit::local`.

No connection emits a non-zero path yet, so add endpoint tests that drive
it through `handle_event`: a path's identifiers routing its datagrams,
connection-ID collisions and exhaustion across both maps, per-path reset
tokens inserted, replaced, and matched, retiring a connection ID and a
path, and a drained connection leaving no records. `RetirePath` carries
`#[allow(dead_code, reason = ...)]` until the protocol produces it.

Count all six `endpoint_route` rows (16, 256, and 4096 connections, at
both connection-ID counts) and the handshake against the merge-base. PR
9897 measured its fast path 2.3% to 2.5% faster on `endpoint_route`, but its
prototype's second connection-ID index left the 256-connection rows 12%
over, most of it in glibc's heap trimming, so attribute any row that moves. Keep `one_path_layout`'s `ConnectionMeta` bound.

The outside review should look hardest at this code because it runs on
every datagram before authentication: collisions across the two maps,
exhaustion accounting, stale or colliding reset tokens, leaks in
`other_paths` and the path maps, and the allocation a spoofed packet for a
known non-zero path's connection ID can cost.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Required

- [The frame codecs](/quest/m3/quic-multipath/frames.md) - `path::Id`
